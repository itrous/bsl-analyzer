use super::{ConsumerPhase, SemanticRuntimeStatus, SharedState};
use crate::graph::GraphState;
use crate::tools::search::MissingIndex;
use crate::workspace_lease::WorkspaceLease;
use std::sync::OnceLock;

pub(super) const WORKSPACE_LEASE_RETRY_EXHAUSTED: &str =
    "workspace lease startup retry budget exhausted";
pub(super) const WORKSPACE_LEASE_RETRY_EXHAUSTED_ERROR: &str =
    "index error: workspace lease startup retry budget exhausted";
pub(super) const WORKSPACE_CACHE_UNAVAILABLE: &str = "workspace cache lease unavailable";
pub(super) const WORKSPACE_CACHE_FOREIGN: &str = "workspace cache belongs to another workspace";

pub(super) fn record_boot_refusal(
    slot: &OnceLock<MissingIndex>,
    graph: &GraphState,
    lease: &WorkspaceLease,
    error: &bsl_search::SearchError,
) {
    let is_cache = lease.coordination_failed()
        || lease.foreign_workspace().is_some()
        || matches!(
            error,
            bsl_search::SearchError::Index(msg)
                if msg == WORKSPACE_LEASE_RETRY_EXHAUSTED
                    || msg == WORKSPACE_CACHE_UNAVAILABLE
                    || msg == WORKSPACE_CACHE_FOREIGN
        );
    if is_cache {
        let message = graph.cache_refusal("search index").unwrap_or_else(|| error.to_string());
        let _ = slot.set(MissingIndex::cache(message));
    } else if let Some(cache) = graph.cache().filter(|_| is_damaged(error)) {
        let _ = slot.set(MissingIndex::failed(format_args!(
            "{error}; the index file {} is damaged: stop the server and delete it, the next start \
             builds it again from the sources",
            cache.search_db_path().display()
        )));
    }
}

/// Whether the file itself is at fault, so that replacing it is what helps. A locked, full or
/// unreadable database is not: deleting that one would lose a good index.
fn is_damaged(error: &bsl_search::SearchError) -> bool {
    use rusqlite::ErrorCode;
    matches!(
        error,
        bsl_search::SearchError::Sqlite(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            )
    )
}

pub(super) fn reject_foreign_workspace<T>(
    lease: &WorkspaceLease,
    outcome: bsl_search::FenceOutcome<Result<T, bsl_search::SearchError>>,
) -> bsl_search::FenceOutcome<Result<T, bsl_search::SearchError>> {
    if matches!(outcome, bsl_search::FenceOutcome::TransientRefusal)
        && lease.foreign_workspace().is_some()
    {
        return bsl_search::FenceOutcome::Applied(Err(bsl_search::SearchError::Index(
            WORKSPACE_CACHE_FOREIGN.to_owned(),
        )));
    }
    outcome
}

impl SharedState {
    /// What stands behind an empty engine slot; `None` while an index is simply being built.
    ///
    /// Read BEFORE the engine slot. The boot lowers its flag with `Release` only after the slot
    /// and refusal state have their final content, so a slot found empty after a refusal is the
    /// slot the refusal speaks of.
    pub(crate) fn missing_index(&self) -> Option<MissingIndex> {
        if self.search_initializing() {
            let message = self.graph.cache_refusal("search index")?;
            // Another live process on the SAME workspace may free the directory within the boot
            // wait; a foreign workspace or failed coordination never lifts on its own.
            let waits = !self.workspace_lease.coordination_failed()
                && self.workspace_lease.foreign_workspace().is_none();
            return Some(if waits {
                MissingIndex::Awaited(message)
            } else {
                MissingIndex::cache(message)
            });
        }
        // Ahead of the boot refusal and runtime status: on a handover reconnecting helps.
        if self.workspace_lease.is_superseded() {
            let message = "another daemon generation superseded this search index; reconnect to \
                           use the current cache";
            return Some(MissingIndex::cache(message.to_owned()));
        }
        if let Some(refusal) = self.search_boot_refusal.get() {
            return Some(refusal.clone());
        }
        if let Some(message) = self.graph.cache_refusal("search index") {
            return Some(MissingIndex::cache(message));
        }
        match &*self.semantic_runtime.lock().ok()? {
            SemanticRuntimeStatus::Failed(error) => {
                if error == WORKSPACE_LEASE_RETRY_EXHAUSTED_ERROR {
                    return Some(MissingIndex::cache(error.clone()));
                }
                Some(MissingIndex::failed(error))
            }
            SemanticRuntimeStatus::EmbeddingFailed(failure) => Some(MissingIndex::failed(failure)),
            _ => {
                let abandoned = self
                    .search_consumer
                    .lock()
                    .is_ok_and(|phase| matches!(*phase, ConsumerPhase::Abandoned));
                abandoned.then(|| {
                    MissingIndex::failed(
                        "workspace search initialization exited without publishing an index",
                    )
                })
            }
        }
    }
}
