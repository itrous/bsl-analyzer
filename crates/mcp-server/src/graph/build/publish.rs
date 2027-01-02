//! Atomic replacement installation, reader pause, and format version guards.

use std::path::Path;

use crate::graph::snapshot::PreparedSnapshotPool;
use crate::graph::state::GraphState;
use crate::workspace_lease::{LeaseOperationError, LeaseOperationOutcome};

use super::{lost_workspace_failure, prepare_failure, LoadFailure, LoadFailureReason};

/// How long an installation waits for the reads in flight before it lets the old graph serve on.
pub(super) const INSTALL_READERS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// When a replacement whose installation found readers is tried again, without being rebuilt.
pub(super) const INSTALL_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(8),
];
pub(super) const INSTALL_RETRY_LAST: std::time::Duration = std::time::Duration::from_secs(30);

/// Open the replacement just renamed in and check it is the publication that was built. A
/// replacement already in place is not replaced again: an open that fails is retried, and one
/// that keeps failing leaves the graph unavailable rather than served from a guess.
pub(super) fn open_installed_replacement(
    graph: &GraphState,
    generation: u64,
    fp_pre: crate::graph_db::GraphFp,
    force_stale: bool,
    out_path: &Path,
    pause: crate::graph::snapshot::ReplacementPause,
) -> Result<PreparedSnapshotPool, LoadFailure> {
    let _open = crate::patch_metrics::time("open_pool");
    let mut last = None;
    for attempt in 0..OPEN_ATTEMPTS {
        if attempt > 0 && graph.pause(std::time::Duration::from_secs(1)) {
            break;
        }
        match graph.prepare_snapshot_pool(generation, fp_pre, force_stale) {
            Ok(mut prepared) => {
                prepared.hold_reads(pause);
                return Ok(prepared);
            }
            Err(error) => last = Some(prepare_failure(error)),
        }
    }
    let failure = last.unwrap_or_else(|| LoadFailure::operation("the daemon is stopping"));
    graph.store.mark_unusable(format!(
        "graph unavailable: the replacement renamed into {} could not be opened ({}); it is \
         rebuilt, not served from a guess",
        out_path.display(),
        failure.message
    ));
    Err(failure)
}

/// How many times a replacement already renamed into place is opened before the graph is
/// declared unavailable.
const OPEN_ATTEMPTS: usize = 3;

/// What an attempt to rename a finished build over the shared database came to.
pub(super) enum Replaced {
    /// The file is in place. Reads stay held until its pool is installed.
    Done(crate::graph::snapshot::ReplacementPause),
    /// A read outlasted [`INSTALL_READERS_WAIT`]: nothing was renamed, and the old file serves on.
    ReadersBusy,
}

impl std::fmt::Debug for Replaced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Done(_) => "Done",
            Self::ReadersBusy => "ReadersBusy",
        })
    }
}

/// Rename a finished build into the shared path, or refuse to.
///
/// A build takes minutes, and a newer daemon generation can claim the workspace's derived
/// caches at any point during one (see [`crate::workspace_lease`]). The rename runs with
/// ownership HELD rather than merely checked: a claim landing between a check and the rename
/// would let this build clobber what the new owner just published.
///
/// No handle of this process is open on the shared file when it is replaced: new reads are held
/// back, the reads in flight get [`INSTALL_READERS_WAIT`] to finish, and the idle handles close.
/// A read that outlasts the wait keeps the old file serving, and nothing is renamed. A rename
/// that fails is not taken for "nothing happened": the file in place is identified, and one
/// that is neither the replacement nor what it replaces leaves the graph unavailable.
///
/// A refused build is removed, unless `keep` — the prepared replacement of a full build, which
/// is kept to be installed again or proven stale.
pub(super) fn publish_or_discard(
    graph: &GraphState,
    tmp_path: &Path,
    out_path: &Path,
    base: Option<&str>,
    keep: bool,
) -> Result<Replaced, LoadFailure> {
    let discard = || {
        if !keep {
            let _ = std::fs::remove_file(tmp_path);
        }
    };
    if !graph.validate_workspace_scope() {
        discard();
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph replacement publication",
        ));
    }
    if graph.lease.is_superseded() || graph.lease.is_released() {
        discard();
        return Err(lost_workspace_failure(graph));
    }
    let pause = match graph.store.pause_for_replacement(INSTALL_READERS_WAIT) {
        crate::graph::snapshot::Pausing::Paused(pause) => pause,
        crate::graph::snapshot::Pausing::ReadersBusy => return Ok(Replaced::ReadersBusy),
        crate::graph::snapshot::Pausing::Retired => {
            discard();
            return Err(lost_workspace_failure(graph));
        }
    };
    let replacement = crate::graph::snapshot::on_disk_identity(tmp_path)
        .ok()
        .flatten()
        .and_then(|identity| identity.publication_id);
    let outcome = graph.lease.publish_short(&mut (), |_| {
        // What an interrupted writer left is finished first — never carried over to the new
        // file or deleted by hand — so the identity read next is the file's settled one.
        crate::graph::snapshot::recover_hot_journal(out_path)
            .map_err(|error| PublishRefusal::Io(std::io::Error::other(error)))?;
        // Re-read under the fence: the database this build replaces must still be the one it
        // was prepared from, and a newer format is not replaced at all.
        let current =
            crate::graph::snapshot::on_disk_identity(out_path).map_err(PublishRefusal::Io)?;
        if let Some(version) = newer_format(current.as_ref()) {
            return Err(PublishRefusal::NewerFormat(version));
        }
        if current.and_then(|identity| identity.publication_id).as_deref() != base {
            return Err(PublishRefusal::StaleBase);
        }
        std::fs::rename(tmp_path, out_path).map_err(PublishRefusal::Io)
    });
    match outcome {
        LeaseOperationOutcome::Applied(()) => Ok(Replaced::Done(pause)),
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
            PublishRefusal::NewerFormat(version),
        )) => {
            discard();
            Err(newer_format_failure(out_path, version))
        }
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
            PublishRefusal::StaleBase,
        )) => {
            discard();
            Err(LoadFailure::new(
                LoadFailureReason::TransientRefusal,
                format!(
                    "graph database {} was replaced while this build was prepared from an \
                     earlier one; the build is prepared again",
                    out_path.display()
                ),
            ))
        }
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
            PublishRefusal::Io(error),
        )) => {
            let message = format!(
                "publishing graph database {} -> {} failed: kind={:?}, raw_os_error={:?}: {error}",
                tmp_path.display(),
                out_path.display(),
                error.kind(),
                error.raw_os_error()
            );
            // A file that cannot be looked at confirms nothing either way.
            let in_place = crate::graph::snapshot::on_disk_identity(out_path)
                .map(|found| found.map(|identity| identity.publication_id));
            if replacement.is_some() && matches!(&in_place, Ok(Some(id)) if *id == replacement) {
                tracing::warn!("{message}; the replacement is in place all the same");
                return Ok(Replaced::Done(pause));
            }
            let untouched = match &in_place {
                Ok(Some(id)) => id.as_deref() == base,
                Ok(None) => base.is_none(),
                Err(_) => false,
            };
            if untouched {
                // Confirmed untouched: the old file serves on once the pause is let go.
                discard();
                return Err(LoadFailure::new(LoadFailureReason::OperationError, message));
            }
            graph.store.mark_unusable(format!(
                "graph unavailable: after a failed replacement ({message}) the file in place is \
                 neither the publication it replaced nor the replacement"
            ));
            Err(LoadFailure::new(LoadFailureReason::OperationError, message))
        }
        LeaseOperationOutcome::OperationError(LeaseOperationError::Lease(error)) => {
            let message = format!(
                "publishing graph database lease failed for {} -> {}: kind={:?}, raw_os_error={:?}: {error}",
                tmp_path.display(),
                out_path.display(),
                error.kind(),
                error.raw_os_error()
            );
            discard();
            Err(LoadFailure::new(LoadFailureReason::OperationError, message))
        }
        LeaseOperationOutcome::TransientRefusal => {
            discard();
            Err(LoadFailure::new(
                LoadFailureReason::TransientRefusal,
                "this daemon could not establish ownership of the workspace's derived caches \
                 when the graph build finished; the build was not published",
            ))
        }
        LeaseOperationOutcome::Superseded | LeaseOperationOutcome::Released => {
            discard();
            Err(lost_workspace_failure(graph))
        }
    }
}

/// Why a finished build was not renamed over the shared database.
enum PublishRefusal {
    /// The shared database is of a format newer than this program writes.
    NewerFormat(u32),
    /// The shared database is no longer the publication this build was prepared from.
    StaleBase,
    Io(std::io::Error),
}

/// The publication a build replaces, or a refusal when the shared database is of a newer
/// format: this program neither reads such a database nor writes over it.
pub(super) fn publication_base(out_path: &Path) -> Result<Option<String>, LoadFailure> {
    let identity =
        crate::graph::snapshot::on_disk_identity(out_path).map_err(LoadFailure::operation)?;
    if let Some(version) = newer_format(identity.as_ref()) {
        return Err(newer_format_failure(out_path, version));
    }
    Ok(identity.and_then(|identity| identity.publication_id))
}

/// The format of a database newer than this program writes, when it is one.
pub(super) fn newer_format(
    identity: Option<&crate::graph::snapshot::OnDiskIdentity>,
) -> Option<u32> {
    identity
        .and_then(|identity| identity.schema_version)
        .filter(|version| *version > crate::graph_db::SCHEMA_VERSION)
}

pub(super) fn newer_format_failure(out_path: &Path, version: u32) -> LoadFailure {
    tracing::error!(
        path = %out_path.display(),
        found = version,
        supported = crate::graph_db::SCHEMA_VERSION,
        "graph database has a newer format; it is not read or overwritten — run the newer \
         program or give this one a separate --cache-dir"
    );
    LoadFailure::new(
        LoadFailureReason::OperationError,
        format!(
            "graph database {} has format {version}, newer than this program's {}; it is not \
             read or overwritten",
            out_path.display(),
            crate::graph_db::SCHEMA_VERSION
        ),
    )
}
