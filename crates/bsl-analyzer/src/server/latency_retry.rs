use anyhow::Result;
use lsp_server::Response;

use super::dispatch::{handle_request, worktree_error_code};
use crate::global_state::{
    GlobalState, LatencyAttemptOutcome, RequestAttemptKey, RequestLifecyclePhase,
};

pub(super) const MAX_LATENCY_ATTEMPTS: u8 = 3;

pub(super) fn handle_latency_request_finished(
    state: &mut GlobalState,
    key: RequestAttemptKey,
    mut outcome: LatencyAttemptOutcome,
) -> Result<()> {
    let Some(lifecycle) = state.request_lifecycles.get(&key.id) else {
        tracing::debug!(request_id = ?key.id, generation = key.generation, attempt = key.attempt, "discarding completion without a live request");
        return Ok(());
    };
    if lifecycle.generation != key.generation
        || lifecycle.attempt != key.attempt
        || lifecycle.phase != RequestLifecyclePhase::Running
    {
        tracing::debug!(
            request_id = ?key.id,
            generation = key.generation,
            attempt = key.attempt,
            "discarding stale latency completion"
        );
        return Ok(());
    }

    if state.request_token_owners.get(&key.id) == Some(&key) {
        state.request_token_owners.remove(&key.id);
        state.request_tokens.remove(&key.id);
    }

    let client_cancelled = lifecycle.client_cancelled;
    let method = lifecycle.method.clone();
    if client_cancelled {
        finish_latency_request(
            state,
            &key,
            Response::new_err(
                key.id.clone(),
                lsp_server::ErrorCode::RequestCanceled as i32,
                "request cancelled".to_string(),
            ),
        );
        return Ok(());
    }

    if matches!(&outcome, LatencyAttemptOutcome::Response(response) if response.error.is_none()) {
        if let Some(&(generation, revision)) = state.shared_request_stamps.get(&key.id) {
            if let Some(owner) = state.analysis_host.owner() {
                if let Err(message) = owner.validate_worktree_read() {
                    let response =
                        Response::new_err(key.id.clone(), worktree_error_code(&message), message);
                    finish_latency_request(state, &key, response);
                    return Ok(());
                }
            }
            if generation != state.shared_request_generation
                || state.analysis_host.view().is_some_and(|view| {
                    !state.analysis_host.accepts_worktree_generation(view.generation())
                })
            {
                outcome = LatencyAttemptOutcome::Cancelled {
                    kind: salsa::Cancelled::PendingWrite,
                    revision,
                };
            }
        }
    }

    let response = match outcome {
        LatencyAttemptOutcome::Response(response) => response,
        LatencyAttemptOutcome::Cancelled { kind: salsa::Cancelled::Local, .. } => {
            Response::new_err(
                key.id.clone(),
                lsp_server::ErrorCode::RequestCanceled as i32,
                "request cancelled".to_string(),
            )
        }
        LatencyAttemptOutcome::Cancelled { kind: salsa::Cancelled::PendingWrite, revision } => {
            let current_revision = state.analysis_host.request_revision();
            match queue_latency_retry(
                state,
                &key,
                &method,
                "pending-write",
                revision,
                current_revision,
                false,
            ) {
                RetryQueueResult::Queued => return Ok(()),
                RetryQueueResult::Refused(refusal) => Response::new_err(
                    key.id.clone(),
                    lsp_server::ErrorCode::ContentModified as i32,
                    refusal.message().to_string(),
                ),
            }
        }
        LatencyAttemptOutcome::Panicked { revision } => {
            tracing::error!(request_id = ?key.id, method, attempt = key.attempt,
                revision = ?revision, "propagated LSP unwind followed a real panic");
            Response::new_err(
                key.id.clone(),
                lsp_server::ErrorCode::InternalError as i32,
                "internal handler panic".to_string(),
            )
        }
        LatencyAttemptOutcome::Cancelled { kind: salsa::Cancelled::PropagatedPanic, revision } => {
            let current_revision = state.analysis_host.request_revision();
            match queue_latency_retry(
                state,
                &key,
                &method,
                "propagated-after-write",
                revision,
                current_revision,
                true,
            ) {
                RetryQueueResult::Queued => return Ok(()),
                RetryQueueResult::Refused(refusal) => Response::new_err(
                    key.id.clone(),
                    lsp_server::ErrorCode::ContentModified as i32,
                    refusal.message().to_string(),
                ),
            }
        }
        LatencyAttemptOutcome::Cancelled { .. } => Response::new_err(
            key.id.clone(),
            lsp_server::ErrorCode::RequestCanceled as i32,
            "request cancelled".to_string(),
        ),
    };
    finish_latency_request(state, &key, response);
    Ok(())
}

pub(super) fn request_origin_matches(
    state: &GlobalState,
    origin: &crate::global_state::RequestOriginGuard,
) -> bool {
    let Ok(uri_path) = origin.uri.to_file_path() else {
        return false;
    };
    let Some(project) = state.project.as_ref() else {
        return false;
    };
    let current_source_roots = project.source_roots();
    let open_file_path = state
        .open_file_uri_ids
        .get(&origin.uri)
        .filter(|file_id| state.open_files.contains(file_id))
        .and_then(|file_id| {
            let vfs = state.vfs.read();
            (file_id.0 < vfs.num_file_ids())
                .then(|| vfs.file_path(*file_id).as_path().to_path_buf())
        });
    let path =
        crate::workspace::canonicalize_shared_path(open_file_path.as_deref().unwrap_or(&uri_path));
    let source_eligible = project_model::is_bsl_source_path(&path)
        && current_source_roots
            .iter()
            .any(|root| path.starts_with(crate::workspace::canonicalize_shared_path(root)))
        && (state.client_named_excluded.contains(&origin.uri)
            || !project.is_source_excluded(&uri_path));
    state.mem_docs.identity(&origin.uri) == Some(origin.identity)
        && state.workspace_root == origin.workspace_root
        && current_source_roots == origin.source_roots
        && source_eligible
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryRefusal {
    MissingOwner,
    StaleOwner,
    ClientCancelled,
    PolicyDisabled,
    RequestUnavailable,
    AttemptLimit,
    /// No open document was captured when the request arrived, so there is nothing
    /// that proves the original position still means the same thing.
    UntrackedOrigin,
    InvalidOrigin,
    NoNewRevision,
}

impl RetryRefusal {
    fn as_str(self) -> &'static str {
        match self {
            Self::MissingOwner => "missing-owner",
            Self::StaleOwner => "stale-owner",
            Self::ClientCancelled => "client-cancelled",
            Self::PolicyDisabled => "policy-disabled",
            Self::RequestUnavailable => "request-unavailable",
            Self::AttemptLimit => "attempt-limit-exhausted",
            Self::UntrackedOrigin => "untracked-origin",
            Self::InvalidOrigin => "invalid-origin",
            Self::NoNewRevision => "no-new-revision",
        }
    }

    pub(super) fn message(self) -> &'static str {
        match self {
            Self::AttemptLimit => "content modified: retry limit exhausted",
            Self::UntrackedOrigin => "content modified: document is not open in the project",
            Self::InvalidOrigin => "content modified: document origin changed",
            Self::PolicyDisabled => "content modified: automatic retry is not permitted",
            Self::NoNewRevision => "content modified: no newer workspace revision",
            Self::ClientCancelled => "request cancelled",
            Self::MissingOwner | Self::StaleOwner => "content modified: request ownership changed",
            Self::RequestUnavailable => "content modified: original request is unavailable",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RetryQueueResult {
    Queued,
    Refused(RetryRefusal),
}

pub(super) fn queue_latency_retry(
    state: &mut GlobalState,
    key: &RequestAttemptKey,
    method: &str,
    reason: &str,
    old_revision: salsa::Revision,
    current_revision: salsa::Revision,
    requires_new_revision: bool,
) -> RetryQueueResult {
    let Some(lifecycle) = state.request_lifecycles.get(&key.id) else {
        tracing::info!(request_id = ?key.id, method, attempt = key.attempt, reason, refusal = "missing-owner", old_revision = ?old_revision, current_revision = ?current_revision, "latency retry refused");
        return RetryQueueResult::Refused(RetryRefusal::MissingOwner);
    };
    let origin_matches =
        lifecycle.origin.as_ref().map(|origin| request_origin_matches(state, origin));
    let refusal = if lifecycle.generation != key.generation
        || lifecycle.attempt != key.attempt
        || lifecycle.phase != RequestLifecyclePhase::Running
    {
        Some(RetryRefusal::StaleOwner)
    } else if lifecycle.client_cancelled {
        Some(RetryRefusal::ClientCancelled)
    } else if !lifecycle.retry_eligible {
        Some(RetryRefusal::PolicyDisabled)
    } else if lifecycle.request.is_none() {
        Some(RetryRefusal::RequestUnavailable)
    } else if lifecycle.attempt >= MAX_LATENCY_ATTEMPTS {
        Some(RetryRefusal::AttemptLimit)
    } else if origin_matches.is_none() {
        Some(RetryRefusal::UntrackedOrigin)
    } else if origin_matches == Some(false) {
        Some(RetryRefusal::InvalidOrigin)
    } else if requires_new_revision && current_revision <= old_revision {
        Some(RetryRefusal::NoNewRevision)
    } else {
        None
    };
    if let Some(refusal) = refusal {
        tracing::info!(request_id = ?key.id, method, attempt = key.attempt, reason, refusal = refusal.as_str(), old_revision = ?old_revision, current_revision = ?current_revision, "latency retry refused");
        return RetryQueueResult::Refused(refusal);
    }

    let attempt = key.attempt + 1;
    let lifecycle = state.request_lifecycles.get_mut(&key.id).expect("checked above");
    lifecycle.attempt = attempt;
    lifecycle.phase = RequestLifecyclePhase::RetryQueued;
    lifecycle.retry_origin_revision = Some(old_revision);
    let retry = RequestAttemptKey { id: key.id.clone(), generation: key.generation, attempt };
    state.pending_latency_retries.push_back(retry);
    tracing::info!(
        request_id = ?key.id,
        method,
        attempt,
        reason,
        old_revision = ?old_revision,
        current_revision = ?current_revision,
        "queued fresh LSP request attempt"
    );
    RetryQueueResult::Queued
}

pub(super) fn finish_latency_request(
    state: &mut GlobalState,
    key: &RequestAttemptKey,
    response: Response,
) {
    if close_latency_lifecycle(state, key) {
        state.respond(response);
    }
}

/// Retire the lifecycle of `key`'s attempt, or report that the attempt is no longer the
/// current one and its terminal response is stale.
fn close_latency_lifecycle(state: &mut GlobalState, key: &RequestAttemptKey) -> bool {
    let current = state.request_lifecycles.get(&key.id).is_some_and(|lifecycle| {
        lifecycle.generation == key.generation && lifecycle.attempt == key.attempt
    });
    if !current {
        tracing::debug!(request_id = ?key.id, generation = key.generation, attempt = key.attempt, "discarding stale terminal response");
        return false;
    }

    state
        .pending_latency_retries
        .retain(|pending| pending.id != key.id || pending.generation != key.generation);
    state.request_lifecycles.remove(&key.id);
    state.shared_request_stamps.remove(&key.id);
    if state
        .request_token_owners
        .get(&key.id)
        .is_some_and(|owner| owner.generation == key.generation)
    {
        state.request_token_owners.remove(&key.id);
        state.request_tokens.remove(&key.id);
    }
    if state.active_workspace_diagnostic.as_ref() == Some(&key.id) {
        state.active_workspace_diagnostic = None;
    }
    tracing::info!(
        request_id = ?key.id,
        generation = key.generation,
        attempt = key.attempt,
        "finalized LSP request"
    );
    true
}

pub(crate) fn admit_pending_latency_retries(state: &mut GlobalState) -> Result<()> {
    while state.task_pool.pool.has_capacity() {
        let Some(key) = state.pending_latency_retries.pop_front() else {
            break;
        };
        let Some(lifecycle) = state.request_lifecycles.get(&key.id) else {
            continue;
        };
        if lifecycle.generation != key.generation
            || lifecycle.attempt != key.attempt
            || lifecycle.phase != RequestLifecyclePhase::RetryQueued
        {
            continue;
        }
        let client_cancelled = lifecycle.client_cancelled;
        let origin_matches =
            lifecycle.origin.as_ref().is_some_and(|origin| request_origin_matches(state, origin));
        let old_revision = lifecycle.retry_origin_revision;
        let request = lifecycle.request.clone();
        let method = lifecycle.method.clone();
        if client_cancelled {
            finish_latency_request(
                state,
                &key,
                Response::new_err(
                    key.id.clone(),
                    lsp_server::ErrorCode::RequestCanceled as i32,
                    "request cancelled".to_string(),
                ),
            );
            continue;
        }
        if !origin_matches {
            let current_revision = state.analysis_host.request_revision();
            let refusal = RetryRefusal::InvalidOrigin;
            tracing::info!(
                request_id = ?key.id,
                method,
                attempt = key.attempt,
                reason = "origin-changed-before-admission",
                refusal = refusal.as_str(),
                old_revision = ?old_revision.unwrap_or(current_revision),
                current_revision = ?current_revision,
                "latency retry refused"
            );
            finish_latency_request(
                state,
                &key,
                Response::new_err(
                    key.id.clone(),
                    lsp_server::ErrorCode::ContentModified as i32,
                    refusal.message().to_string(),
                ),
            );
            continue;
        }
        let request = request.expect("eligible retry retains request");
        tracing::info!(
            request_id = ?key.id,
            method,
            attempt = key.attempt,
            "admitting fresh LSP request attempt"
        );
        state.retry_dispatch = Some(key.clone());
        if let Err(error) = handle_request(state, request) {
            state.retry_dispatch = None;
            tracing::warn!(request_id = ?key.id, attempt = key.attempt, ?error, "retry dispatch failed");
            finish_latency_request(
                state,
                &key,
                Response::new_err(
                    key.id.clone(),
                    lsp_server::ErrorCode::ContentModified as i32,
                    "content modified".to_string(),
                ),
            );
        } else if state.retry_dispatch.take().is_some() {
            // The dispatcher answered without admitting the attempt (declined while loading
            // or busy), so only its lifecycle is left to close.
            close_latency_lifecycle(state, &key);
        }
    }
    Ok(())
}
