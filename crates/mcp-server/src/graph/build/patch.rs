//! Private-candidate and in-place SQLite patch application.

use std::path::{Path, PathBuf};

use crate::graph::state::{lock_recover, GraphState};
use crate::workspace_lease::{LeaseOperationError, LeaseOperationOutcome};

use super::candidate::{
    candidate_marker_path, hold_candidate_until, inspect_candidate, left_before_installation,
    remove_candidate_files, write_candidate_marker, CandidateMarker, CandidateState,
};
use super::catchup::{
    catch_up_straddled_candidate, record_retry_busy, INCREMENTAL_CANDIDATE_BUDGET,
};
use super::publish::{
    newer_format, newer_format_failure, publish_or_discard, Replaced, INSTALL_READERS_WAIT,
};
use super::{lost_workspace_failure, BuildCoherence, LoadFailure, LoadFailureReason};

/// What identifies one attempt to patch: the publication it is written over, the fingerprint it
/// leads to and the files it rewrites. An attempt of the same plan that outlasts its SQL budget
/// twice is not tried a third time.
#[derive(Clone, PartialEq, Eq)]
pub(in crate::graph) struct PatchPlan {
    pub(super) base: Option<String>,
    pub(super) target: crate::graph_db::GraphFp,
    pub(super) changed: Vec<PathBuf>,
}

pub(super) struct PatchApplication {
    pub(super) modules: usize,
    pub(super) reprojected: usize,
    pub(super) generation: u64,
    pub(super) fingerprint: crate::graph_db::GraphFp,
    pub(super) force_stale: bool,
    /// A private candidate proves the hub only through this retained cursor frontier.
    pub(super) observed_through: Option<u64>,
    pub(super) pause: crate::graph::snapshot::ReplacementPause,
}

impl GraphState {
    /// Count one overrun of `plan`'s budget; the count is of this process only and starts again
    /// when the plan changes.
    pub(super) fn note_patch_overrun(&self, plan: &PatchPlan) -> u32 {
        let mut overruns = lock_recover(&self.patch_overruns);
        match overruns.as_mut() {
            Some((seen, count)) if seen == plan => {
                *count += 1;
                *count
            }
            _ => {
                *overruns = Some((plan.clone(), 1));
                1
            }
        }
    }

    pub(super) fn patch_was_overrun(&self, plan: &PatchPlan) -> bool {
        lock_recover(&self.patch_overruns)
            .as_ref()
            .is_some_and(|(seen, count)| seen == plan && *count > 0)
    }
}

/// Leave the graph file as a rolled-back write found it: served on when it still holds the
/// publication it held before — its modification time moved, and the store is told the file is
/// the same one — and unavailable when it holds anything else or cannot be looked at.
fn settle_after_rollback(
    graph: &GraphState,
    db_path: &Path,
    base: Option<&str>,
    pause: &crate::graph::snapshot::ReplacementPause,
) {
    match crate::graph::snapshot::on_disk_identity(db_path) {
        Ok(Some(identity)) if identity.publication_id.as_deref() == base => {
            graph.store.accept_rewritten_file(db_path, pause);
        }
        other => graph.store.mark_unusable(format!(
            "graph unavailable: after a rolled-back write the file in place is not the \
             publication it held before ({})",
            match other {
                Ok(_) => "another publication or none".to_owned(),
                Err(error) => error.to_string(),
            }
        )),
    }
}

/// Apply one supported patch to an online backup, then use the existing candidate installer.
/// Copying and SQL hold neither the published-read pause nor the workspace lease.
#[allow(clippy::too_many_arguments, reason = "handed through from the one caller")]
pub(super) fn apply_patch_candidate(
    graph: &GraphState,
    project: &crate::graph::ProjectSnapshot,
    universe: &crate::graph::universe::ScannedUniverse,
    patch: &crate::graph_db::BodyPatch,
    meta: &crate::graph_db::GraphMeta,
    db_path: &Path,
    plan: &PatchPlan,
    coherence: BuildCoherence,
) -> Result<PatchApplication, LoadFailure> {
    let started = std::time::Instant::now();
    let deadline = started + INCREMENTAL_CANDIDATE_BUDGET;
    let mut discarded = false;
    let result = apply_patch_candidate_inner(
        graph,
        project,
        universe,
        patch,
        meta,
        db_path,
        plan,
        coherence,
        deadline,
        &mut discarded,
    );
    let outcome = match &result {
        Ok(_) => "published",
        Err(failure) if failure.reason == LoadFailureReason::TransientRefusal => {
            if discarded {
                "discarded"
            } else {
                "candidate_pending"
            }
        }
        Err(_) => "failed",
    };
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "incremental_reload",
                "budget_or_straddle",
                "candidate_install",
                outcome,
            )
            .with_counts(
                Some(plan.changed.len() as u64),
                Some(patch.reprojected_modules() as u64),
                Some(INCREMENTAL_CANDIDATE_BUDGET.as_millis() as u64),
                Some(started.elapsed().as_millis() as u64),
            )
            .with_category("private_candidate"),
        );
    }
    if let Err(failure) = &result {
        tracing::warn!(graph_operation = outcome, reason_code = ?failure.reason, "private graph candidate did not publish");
    }
    result
}

#[allow(clippy::too_many_arguments, reason = "the patch inputs, a deadline and a discard flag")]
pub(super) fn apply_patch_candidate_inner(
    graph: &GraphState,
    project: &crate::graph::ProjectSnapshot,
    universe: &crate::graph::universe::ScannedUniverse,
    patch: &crate::graph_db::BodyPatch,
    meta: &crate::graph_db::GraphMeta,
    db_path: &Path,
    plan: &PatchPlan,
    coherence: BuildCoherence,
    deadline: std::time::Instant,
    discarded: &mut bool,
) -> Result<PatchApplication, LoadFailure> {
    use rusqlite::backup::{Backup, StepResult};

    let started = std::time::Instant::now();
    let coherence_cutoff = coherence.cutoff;
    let has_cursor = coherence.cursor.is_some();
    let mut published_fingerprint = plan.target;
    let mut published_frontier = coherence_cutoff;
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "incremental_reload",
                "budget_or_straddle",
                "backup",
                "started",
            )
            .with_counts(
                Some(plan.changed.len() as u64),
                Some(patch.reprojected_modules() as u64),
                Some(INCREMENTAL_CANDIDATE_BUDGET.as_millis() as u64),
                Some(0),
            )
            .with_category("private_candidate"),
        );
    }
    if !graph.validate_workspace_scope() {
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph candidate preparation",
        ));
    }
    let cache = graph.cache().expect("workspace graph has cache layout");
    let candidate = cache.graph_candidate_path();
    let candidate_lock =
        hold_candidate_until(graph, &cache.graph_candidate_lock_path(), Some(deadline));
    let _candidate_lock = match candidate_lock {
        Ok(lock) => lock,
        Err(failure) => {
            if failure.reason == LoadFailureReason::TransientRefusal {
                record_retry_busy(
                    "candidate_lock",
                    "backup_lock",
                    Some(plan.changed.len() as u64),
                    Some(patch.reprojected_modules() as u64),
                    Some(INCREMENTAL_CANDIDATE_BUDGET),
                );
            }
            return Err(failure);
        }
    };
    let base = plan.base.as_deref();
    let target = plan.target;

    let reusable = match inspect_candidate(&candidate, base, target, universe.clean()) {
        CandidateState::Reusable { revision, .. } if revision == meta.revision => Some(revision),
        CandidateState::Reusable { .. } => None,
        CandidateState::Blocked(reason) => return Err(LoadFailure::operation(reason)),
        CandidateState::Absent | CandidateState::Stale => None,
    };
    let reused_candidate = reusable.is_some();
    let mut candidate_force_stale = false;
    let revision = if let Some(revision) = reusable {
        revision
    } else {
        if candidate.exists() {
            // gate-exempt: graph cache candidate marker, not a configuration source
            let marker = std::fs::read_to_string(candidate_marker_path(&candidate))
                .ok()
                .and_then(|text| serde_json::from_str::<CandidateMarker>(&text).ok());
            if !matches!(marker, Some(marker) if marker.format <= crate::graph_db::SCHEMA_VERSION) {
                return Err(LoadFailure::operation(format!(
                    "an unrelated graph replacement is at {}; it is neither used nor overwritten",
                    candidate.display()
                )));
            }
            for suffix in ["", "-wal", "-shm"] {
                let path = candidate.with_file_name(format!(
                    "{}{suffix}",
                    candidate
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("bsl-graph.pending.db")
                ));
                if path.exists() {
                    std::fs::remove_file(path).map_err(LoadFailure::operation)?;
                }
            }
        }
        let mut marker = CandidateMarker {
            format: crate::graph_db::SCHEMA_VERSION,
            base: base.map(str::to_owned),
            complete: false,
        };
        write_candidate_marker(&candidate, &marker)?;
        let file_use = graph.store.use_file().map_err(|_| lost_workspace_failure(graph))?;
        crate::graph::snapshot::recover_hot_journal(db_path).map_err(LoadFailure::operation)?;
        let source_identity =
            crate::graph::snapshot::on_disk_identity(db_path).map_err(LoadFailure::operation)?;
        if source_identity.as_ref().and_then(|identity| identity.publication_id.as_deref()) != base
        {
            return Err(LoadFailure::refused("published graph changed before the private backup"));
        }
        let source = rusqlite::Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .map_err(LoadFailure::operation)?;
        let mut destination =
            rusqlite::Connection::open(&candidate).map_err(LoadFailure::operation)?;
        #[cfg(test)]
        graph.prepare_backup_destination_for_test(&destination);
        {
            let _backup = crate::patch_metrics::time("backup");
            let backup = Backup::new(&source, &mut destination).map_err(LoadFailure::operation)?;
            loop {
                if std::time::Instant::now() >= deadline {
                    return Err(LoadFailure::refused(
                        "incremental graph candidate reached its 60-second deadline during backup",
                    ));
                }
                if graph.stop.is_stopped() {
                    return Err(left_before_installation(
                        graph,
                        "the graph backup was still in progress when this daemon stopped",
                    ));
                }
                if !graph.validate_workspace_scope() || graph.lease_is_terminal() {
                    return Err(lost_workspace_failure(graph));
                }
                match backup.step(128).map_err(LoadFailure::operation)? {
                    StepResult::Done => break,
                    StepResult::More => {}
                    StepResult::Busy | StepResult::Locked => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    other => {
                        return Err(LoadFailure::operation(format!(
                            "SQLite online backup returned unexpected step result: {other:?}"
                        )));
                    }
                }
            }
        }
        drop(destination);
        let copied_identity =
            crate::graph::snapshot::on_disk_identity(&candidate).map_err(LoadFailure::operation)?;
        if copied_identity.as_ref().and_then(|identity| identity.publication_id.as_deref()) != base
        {
            return Err(LoadFailure::refused(
                "online graph backup did not preserve its source publication",
            ));
        }
        drop(source);
        drop(file_use);
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return Err(LoadFailure::refused(
                "incremental graph candidate reached its 60-second deadline before SQL",
            ));
        }
        let transaction = crate::graph_db::begin_body_patch(
            &candidate, project, universe, patch, meta, false, remaining,
        )
        .map_err(|error| match error {
            crate::graph_db::PatchError::Busy => {
                record_retry_busy(
                    "candidate_sql_lock",
                    "candidate_sql",
                    Some(plan.changed.len() as u64),
                    Some(patch.reprojected_modules() as u64),
                    Some(remaining),
                );
                LoadFailure::refused("private graph candidate is busy")
            }
            crate::graph_db::PatchError::Budget => {
                if let Some(context) = bsl_search::lifecycle::Context::current() {
                    context.graph_event(
                        bsl_search::lifecycle::GraphObservation::new(
                            "incremental_reload",
                            "sql_budget",
                            "candidate_sql",
                            "budget_exhausted",
                        )
                        .with_counts(
                            Some(plan.changed.len() as u64),
                            Some(patch.reprojected_modules() as u64),
                            Some(INCREMENTAL_CANDIDATE_BUDGET.as_millis() as u64),
                            Some(started.elapsed().as_millis() as u64),
                        )
                        .with_category("budget_retry"),
                    );
                }
                LoadFailure::refused(
                    "incremental graph candidate reached its 60-second SQL deadline",
                )
            }
            crate::graph_db::PatchError::Failed(error) => LoadFailure::operation(error),
        })?;
        #[cfg(test)]
        graph.enter_patch_precommit_hook();
        let commit = crate::patch_metrics::time("candidate_commit");
        transaction.commit().map_err(LoadFailure::operation)?;
        drop(commit);
        if std::time::Instant::now() >= deadline {
            return Err(LoadFailure::refused(
                "incremental graph candidate reached its 60-second deadline after SQL",
            ));
        }
        crate::graph_query::GraphDb::open(&candidate)
            .and_then(|db| db.quick_check())
            .map_err(LoadFailure::operation)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&candidate)
            .and_then(|file| file.sync_all())
            .map_err(LoadFailure::operation)?;
        let post_project = crate::graph::ProjectSnapshot::load_excluding(
            graph.workspace_root.as_deref().expect("workspace graph has a root"),
            &graph.cache_exclusions(),
        );
        let post = crate::graph::universe::ScannedUniverse::scan_project(&post_project);
        let fp_post = graph
            .fingerprint_of(&post.stats, &post_project)
            .ok_or_else(|| LoadFailure::operation("incomplete candidate post-scan fingerprint"))?;
        if std::time::Instant::now() >= deadline {
            return Err(LoadFailure::refused(
                "incremental graph candidate reached its 60-second deadline during final validation",
            ));
        }
        if !graph.validate_workspace_scope() {
            return Err(LoadFailure::operation(
                "workspace cache scope changed during private graph candidate preparation",
            ));
        }
        let hub_unhealthy = graph.change_hub.as_ref().is_some_and(|hub| {
            !matches!(
                hub.health_for(lock_recover(&graph.hub_cursor).peek()),
                crate::change_hub::Health::Healthy
            )
        });
        let observed_straddle = graph.observation() > coherence_cutoff || fp_post != target;
        candidate_force_stale = !post.clean() || hub_unhealthy;
        if observed_straddle {
            let mut pending = crate::graph::state::PendingCandidate {
                path: candidate.clone(),
                base: base.map(str::to_owned),
                topology: project.portable_topology,
                frontier: coherence_cutoff,
                dirty_paths: std::collections::HashSet::new(),
                cursor: coherence.cursor,
                resumable: true,
            };
            let root = graph.workspace_root.as_deref().expect("workspace graph has a root");
            let caught_up = catch_up_straddled_candidate(
                root,
                graph,
                &candidate,
                project,
                meta.revision,
                base,
                &mut pending,
                deadline,
            );
            match caught_up {
                Err(error) => {
                    if error.reason == LoadFailureReason::TransientRefusal && pending.resumable {
                        *lock_recover(&graph.pending_candidate) = Some(pending);
                    }
                    return Err(error);
                }
                Ok(result) => match result {
                    Some((caught_up_fingerprint, true)) => {
                        published_fingerprint = caught_up_fingerprint;
                        published_frontier = pending.frontier;
                        candidate_force_stale = false;
                        let connection = rusqlite::Connection::open(&candidate)
                            .map_err(LoadFailure::operation)?;
                        connection
                            .execute_batch("BEGIN IMMEDIATE;")
                            .map_err(LoadFailure::operation)?;
                        for (key, value) in [
                            ("revision", meta.revision.to_string()),
                            ("fingerprint", caught_up_fingerprint.files.to_string()),
                            ("topology_fp", caught_up_fingerprint.topology.to_string()),
                            ("platform_help_fp", caught_up_fingerprint.platform_help.to_string()),
                            ("force_stale", "0".to_owned()),
                            ("publication_id", graph.next_publication_id()),
                        ] {
                            connection
                                .execute(
                                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                                    rusqlite::params![key, value],
                                )
                                .map_err(LoadFailure::operation)?;
                        }
                        connection.execute_batch("COMMIT;").map_err(LoadFailure::operation)?;
                        drop(connection);
                        crate::graph_query::GraphDb::open(&candidate)
                            .and_then(|db| db.quick_check())
                            .map_err(LoadFailure::operation)?;
                        std::fs::OpenOptions::new()
                            .write(true)
                            .open(&candidate)
                            .and_then(|file| file.sync_all())
                            .map_err(LoadFailure::operation)?;
                    }
                    _ => {
                        if pending.resumable {
                            marker.complete = false;
                            write_candidate_marker(&candidate, &marker)?;
                            *lock_recover(&graph.pending_candidate) = Some(pending);
                            return Err(LoadFailure::refused(
                                "workspace changed while the private graph candidate was prepared; catch-up remains pending",
                            ));
                        }
                        *discarded = true;
                        remove_candidate_files(&candidate);
                        return Err(LoadFailure::refused(
                            "workspace changed while the private graph candidate was prepared; private candidate discarded",
                        ));
                    }
                },
            }
        } else {
            published_fingerprint = fp_post;
            if candidate_force_stale {
                let connection =
                    rusqlite::Connection::open(&candidate).map_err(LoadFailure::operation)?;
                connection
                    .execute(
                        "INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', '1')",
                        [],
                    )
                    .map_err(LoadFailure::operation)?;
                drop(connection);
                crate::graph_query::GraphDb::open(&candidate)
                    .and_then(|db| db.quick_check())
                    .map_err(LoadFailure::operation)?;
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(&candidate)
                    .and_then(|file| file.sync_all())
                    .map_err(LoadFailure::operation)?;
            }
        }
        if std::time::Instant::now() >= deadline {
            marker.complete = false;
            write_candidate_marker(&candidate, &marker)?;
            return Err(LoadFailure::refused(
                "incremental graph candidate reached its 60-second deadline before installation",
            ));
        }
        marker.complete = true;
        write_candidate_marker(&candidate, &marker)?;
        crate::graph_db::record_candidate(
            std::fs::metadata(&candidate).map_err(LoadFailure::operation)?.len(),
        );
        meta.revision
    };

    if reused_candidate {
        let post_project = crate::graph::ProjectSnapshot::load_excluding(
            graph.workspace_root.as_deref().expect("workspace graph has a root"),
            &graph.cache_exclusions(),
        );
        let post = crate::graph::universe::ScannedUniverse::scan_project(&post_project);
        let Some(fp_post) = graph.fingerprint_of(&post.stats, &post_project) else {
            return Err(LoadFailure::operation(
                "incomplete fingerprint while validating the private graph candidate",
            ));
        };
        if !graph.validate_workspace_scope() {
            return Err(LoadFailure::operation(
                "workspace cache scope changed while validating the private graph candidate",
            ));
        }
        let hub_unhealthy = graph.change_hub.as_ref().is_some_and(|hub| {
            !matches!(
                hub.health_for(lock_recover(&graph.hub_cursor).peek()),
                crate::change_hub::Health::Healthy
            )
        });
        if graph.observation() > coherence_cutoff || fp_post != target {
            let marker_path = candidate_marker_path(&candidate);
            // gate-exempt: graph cache candidate marker, not a configuration source
            if let Ok(text) = std::fs::read_to_string(&marker_path) {
                if let Ok(mut marker) = serde_json::from_str::<CandidateMarker>(&text) {
                    marker.complete = false;
                    write_candidate_marker(&candidate, &marker)?;
                }
            }
            return Err(LoadFailure::refused(
                "reused graph candidate lost its source coherence before installation",
            ));
        }
        published_fingerprint = fp_post;
        candidate_force_stale = !post.clean() || hub_unhealthy;
        if candidate_force_stale {
            let connection =
                rusqlite::Connection::open(&candidate).map_err(LoadFailure::operation)?;
            connection
                .execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', '1')", [])
                .map_err(LoadFailure::operation)?;
            drop(connection);
            crate::graph_query::GraphDb::open(&candidate)
                .and_then(|db| db.quick_check())
                .map_err(LoadFailure::operation)?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&candidate)
                .and_then(|file| file.sync_all())
                .map_err(LoadFailure::operation)?;
        }
    }

    if deadline.saturating_duration_since(std::time::Instant::now()) < INSTALL_READERS_WAIT {
        return Err(LoadFailure::refused(
            "incremental graph candidate has insufficient budget for the bounded reader wait",
        ));
    }
    let _replace = crate::patch_metrics::time("replace");
    match publish_or_discard(graph, &candidate, db_path, base, true)? {
        Replaced::Done(pause) => {
            let _ = std::fs::remove_file(candidate_marker_path(&candidate));
            tracing::info!(
                graph_operation = "patched_candidate",
                generation = revision,
                "incremental graph candidate installed"
            );
            Ok(PatchApplication {
                modules: patch.modules(),
                reprojected: patch.reprojected_modules(),
                generation: revision,
                fingerprint: published_fingerprint,
                force_stale: candidate_force_stale,
                observed_through: has_cursor.then_some(published_frontier),
                pause,
            })
        }
        Replaced::ReadersBusy => Err(LoadFailure::refused(
            "graph readers delayed candidate installation; the prepared candidate remains pending",
        )),
    }
}

/// Write a computed patch into the graph file in one transaction and commit it under the lease.
///
/// Reads are held back by `pause` while the SQL is applied, and the transaction counts as a use
/// of the file: an owner that loses the graph waits for its return, so the rollback of an
/// unfinished transaction comes before the file is handed on. The lease is held only for the
/// commit, never for the SQL. A commit that fails is not taken for "nothing happened": the file
/// is recovered and identified by its `publication_id`, and one that is neither the old
/// publication nor the new one leaves the graph unavailable.
#[allow(
    clippy::too_many_arguments,
    reason = "one call site; each argument is a distinct input of the write"
)]
pub(super) fn write_patch_in_place(
    graph: &GraphState,
    project: &crate::graph::ProjectSnapshot,
    universe: &crate::graph::universe::ScannedUniverse,
    patch: &crate::graph_db::BodyPatch,
    meta: &crate::graph_db::GraphMeta,
    force_stale: bool,
    db_path: &Path,
    plan: &PatchPlan,
    coherence_cutoff: u64,
    sql_budget: std::time::Duration,
    pause: crate::graph::snapshot::ReplacementPause,
    coherence: &mut Option<BuildCoherence>,
) -> Result<PatchApplication, LoadFailure> {
    if !graph.validate_workspace_scope() {
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph patch preparation",
        ));
    }
    let base = plan.base.as_deref();
    let file_use = graph.store.use_file().map_err(|_| lost_workspace_failure(graph))?;
    crate::graph::snapshot::recover_hot_journal(db_path).map_err(LoadFailure::operation)?;
    let current = crate::graph::snapshot::on_disk_identity(db_path)
        .map_err(|error| LoadFailure::operation(error.to_string()))?;
    if let Some(version) = newer_format(current.as_ref()) {
        return Err(newer_format_failure(db_path, version));
    }
    if current.and_then(|identity| identity.publication_id).as_deref() != base {
        return Err(LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            format!(
                "graph database {} was replaced while this patch was prepared from an earlier \
                 one; the patch is prepared again",
                db_path.display()
            ),
        ));
    }
    let transaction = match crate::graph_db::begin_body_patch(
        db_path,
        project,
        universe,
        patch,
        meta,
        force_stale,
        sql_budget,
    ) {
        Ok(transaction) => transaction,
        Err(error) => {
            settle_after_rollback(graph, db_path, base, &pause);
            return Err(match error {
                crate::graph_db::PatchError::Busy => {
                    record_retry_busy(
                        "published_sql_lock",
                        "patch_sql",
                        Some(plan.changed.len() as u64),
                        Some(patch.reprojected_modules() as u64),
                        Some(sql_budget),
                    );
                    LoadFailure::new(
                        LoadFailureReason::TransientRefusal,
                        "another process holds the graph file's write lock; the patch is prepared \
                         again on the next reload",
                    )
                }
                crate::graph_db::PatchError::Budget => {
                    let overruns = graph.note_patch_overrun(plan);
                    if let Some(context) = bsl_search::lifecycle::Context::current() {
                        context.graph_event(
                            bsl_search::lifecycle::GraphObservation::new(
                                "incremental_reload",
                                "sql_budget",
                                "patch_sql",
                                "private_candidate",
                            )
                            .with_counts(
                                Some(plan.changed.len() as u64),
                                Some(patch.reprojected_modules() as u64),
                                Some(sql_budget.as_millis() as u64),
                                None,
                            )
                            .with_category("budget_retry"),
                        );
                    }
                    tracing::warn!(
                        overruns,
                        graph_operation = "retry_budget",
                        "applying a graph patch outlasted its budget"
                    );
                    drop(pause);
                    drop(file_use);
                    return apply_patch_candidate(
                        graph,
                        project,
                        universe,
                        patch,
                        meta,
                        db_path,
                        plan,
                        coherence
                            .take()
                            .unwrap_or(BuildCoherence { cursor: None, cutoff: coherence_cutoff }),
                    );
                }
                crate::graph_db::PatchError::Failed(error) => LoadFailure::operation(error),
            });
        }
    };
    #[cfg(test)]
    graph.enter_patch_precommit_hook();
    let hub_unhealthy = graph.change_hub.as_ref().is_some_and(|hub| {
        !matches!(
            hub.health_for(lock_recover(&graph.hub_cursor).peek()),
            crate::change_hub::Health::Healthy
        )
    });
    if graph.observation() > coherence_cutoff || hub_unhealthy {
        let rollback = crate::patch_metrics::time("rollback_precommit");
        drop(transaction);
        drop(rollback);
        settle_after_rollback(graph, db_path, base, &pause);
        return Err(LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            "workspace changed before graph patch commit; the published graph was preserved",
        ));
    }
    if !graph.validate_workspace_scope() {
        let rollback = crate::patch_metrics::time("rollback_precommit");
        drop(transaction);
        drop(rollback);
        settle_after_rollback(graph, db_path, base, &pause);
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph patch publication",
        ));
    }
    let mut held = Some(transaction);
    let outcome = graph.lease.publish_short(&mut held, |held| {
        let _commit = crate::patch_metrics::time("commit");
        held.take().expect("the transaction is committed once").commit()
    });
    match outcome {
        LeaseOperationOutcome::Applied(_) => Ok(PatchApplication {
            modules: patch.modules(),
            reprojected: patch.reprojected_modules(),
            generation: meta.revision,
            fingerprint: meta.fingerprint,
            force_stale,
            observed_through: None,
            pause,
        }),
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(error)) => {
            drop(held);
            let message =
                format!("committing the graph patch into {} failed: {error}", db_path.display());
            let after = crate::graph::snapshot::recover_hot_journal(db_path).and_then(|()| {
                crate::graph::snapshot::on_disk_identity(db_path).map_err(Into::into)
            });
            match after {
                Ok(Some(identity))
                    if identity.publication_id.as_deref() == Some(meta.publication_id.as_str()) =>
                {
                    tracing::warn!("{message}; the patch is committed all the same");
                    Ok(PatchApplication {
                        modules: patch.modules(),
                        reprojected: patch.reprojected_modules(),
                        generation: meta.revision,
                        fingerprint: meta.fingerprint,
                        force_stale,
                        observed_through: None,
                        pause,
                    })
                }
                Ok(Some(identity)) if identity.publication_id.as_deref() == base => {
                    graph.store.accept_rewritten_file(db_path, &pause);
                    Err(LoadFailure::operation(message))
                }
                _ => {
                    graph.store.mark_unusable(format!(
                        "graph unavailable: after a failed commit ({message}) the file in place \
                         is neither the publication it patched nor the patch"
                    ));
                    Err(LoadFailure::operation(message))
                }
            }
        }
        LeaseOperationOutcome::OperationError(LeaseOperationError::Lease(error)) => {
            drop(held);
            settle_after_rollback(graph, db_path, base, &pause);
            Err(LoadFailure::operation(format!(
                "publishing the graph patch lease failed for {}: {error}",
                db_path.display()
            )))
        }
        LeaseOperationOutcome::TransientRefusal => {
            drop(held);
            settle_after_rollback(graph, db_path, base, &pause);
            Err(LoadFailure::new(
                LoadFailureReason::TransientRefusal,
                "this daemon could not establish ownership of the workspace's derived caches \
                 when the graph patch was ready; it was not committed",
            ))
        }
        LeaseOperationOutcome::Superseded | LeaseOperationOutcome::Released => {
            // Rolled back here, while the transaction still counts as a use of the file.
            drop(held);
            Err(lost_workspace_failure(graph))
        }
    }
}
