//! Background graph build, cache adoption, and SQLite publication work.

use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(test)]
use std::sync::atomic::Ordering;

use bsl_search::SearchEngine;

#[cfg(test)]
use crate::cache::graph_db_path;
use crate::graph_query::GraphDb;
use crate::workspace_lease::{LeaseOperationError, LeaseOperationOutcome};

#[cfg(test)]
use super::input::GRAPH_SOURCE_ROOT;
#[cfg(test)]
use super::scan::workspace_fingerprint;
use super::snapshot::{PreparedSnapshotPool, SnapshotInstallError, SnapshotPrepareError};
use super::state::{lock_recover, GraphState, Published, ReloadState};
use super::types::GraphStatus;
use stdx::batch::BatchBudget;

/// Modules whose edges are projected per batch when building the on-disk graph,
/// capped by count and by source bytes: a batch's syntax trees, lowered bodies and
/// inference scale with its bytes, and 500 modules of a large configuration range
/// from under a megabyte to well over a hundred, so the byte cap is what bounds
/// the build's peak while the resident method index resolves cross-batch calls.
pub(crate) const GRAPH_BUILD_BATCH: BatchBudget = BatchBudget::files(500).with_bytes(32 << 20);

#[cfg(test)]
fn graph_build_path(path: &Path) -> PathBuf {
    // Backend generations can overlap within one process as well as across processes.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let build = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_extension(format!("db.building.{}.{build}", std::process::id()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LoadFailureReason {
    TransientRefusal,
    Superseded,
    Released,
    OperationError,
}

#[derive(Clone, Debug)]
pub(super) struct LoadFailure {
    pub(super) reason: LoadFailureReason,
    pub(super) message: String,
}

impl LoadFailure {
    fn new(reason: LoadFailureReason, message: impl Into<String>) -> Self {
        Self { reason, message: message.into() }
    }

    pub(super) fn operation(error: impl std::fmt::Display) -> Self {
        Self::new(LoadFailureReason::OperationError, error.to_string())
    }

    fn lifecycle_outcome(&self) -> bsl_search::lifecycle::Outcome {
        use bsl_search::lifecycle::Outcome;
        match self.reason {
            LoadFailureReason::TransientRefusal => Outcome::Refused,
            LoadFailureReason::Superseded | LoadFailureReason::Released => Outcome::Interrupted,
            LoadFailureReason::OperationError => Outcome::Failed,
        }
    }

    pub(super) fn refused(message: impl Into<String>) -> Self {
        Self::new(LoadFailureReason::TransientRefusal, message)
    }
}

impl std::fmt::Display for LoadFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoadFailure {}

use super::scan::relative_event_path;

fn install_failure(
    outcome: LeaseOperationOutcome<(), SnapshotInstallError>,
) -> Result<(), LoadFailure> {
    match outcome {
        LeaseOperationOutcome::Applied(()) => Ok(()),
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
            SnapshotInstallError::Changed,
        )) => Err(LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            "graph path changed before the prepared snapshot pool could be installed",
        )),
        LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
            SnapshotInstallError::Operation(message),
        )) => Err(LoadFailure::new(LoadFailureReason::OperationError, message)),
        LeaseOperationOutcome::OperationError(LeaseOperationError::Lease(error)) => {
            Err(LoadFailure::operation(error))
        }
        LeaseOperationOutcome::TransientRefusal => Err(LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            "workspace cache ownership was temporarily unavailable during graph snapshot install",
        )),
        LeaseOperationOutcome::Superseded => Err(LoadFailure::new(
            LoadFailureReason::Superseded,
            "workspace cache ownership was superseded before graph snapshot install",
        )),
        LeaseOperationOutcome::Released => Err(LoadFailure::new(
            LoadFailureReason::Released,
            "workspace cache ownership was released before graph snapshot install",
        )),
    }
}

fn prepare_failure(error: SnapshotPrepareError) -> LoadFailure {
    match error {
        SnapshotPrepareError::Changed => LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            "graph changed while its snapshot pool was being prepared",
        ),
        SnapshotPrepareError::Open(error) => LoadFailure::new(
            LoadFailureReason::OperationError,
            format!("preparing graph snapshot pool: {error}"),
        ),
    }
}

pub(super) enum PublishAttemptOutcome {
    Published,
    FallBack,
    Refused(LoadFailure),
}

#[cfg(test)]
thread_local! {
    static FUSED_FILE_COMMITTED_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

impl GraphState {
    /// Give the search work triggered by a graph publication one bounded parent operation id.
    fn notify_graph_published(&self, topology_changed: bool) {
        let Some(path) = self.graph_db_path() else {
            self.notify_published(topology_changed);
            return;
        };
        if let Some(context) = bsl_search::lifecycle::Context::current() {
            context.in_scope(|| self.notify_published(topology_changed));
            return;
        }
        let operation =
            bsl_search::lifecycle::Batch::new(&path, bsl_search::lifecycle::Reason::GraphReload);
        let context = operation.context();
        context.in_scope(|| self.notify_published(topology_changed));
        operation.finish(bsl_search::lifecycle::Outcome::Completed);
    }

    /// The fused cold build, and the report of its own outcome.
    ///
    /// Reported HERE, while the ticket this build was admitted on is still carried. The grant
    /// leaves the slot the moment the build takes it, so a failure recorded after the carry has
    /// been dropped finds an empty slot and names the primary lane by default — which turned a
    /// build only the marks financed into a primary failure with a retry budget nothing bought.
    pub(super) fn run_fused_cold_build(
        &self,
        engine: &mut SearchEngine,
        source_path: &Path,
        observed_through: u64,
    ) -> Result<Vec<bsl_search::FileKey>, LoadFailure> {
        let _disk_read = self
            .disk_gate
            .try_read()
            .map_err(|_| LoadFailure::refused("workspace filesystem transaction is in progress"))?;
        let path = self.graph_db_path().unwrap_or_else(|| source_path.to_path_buf());
        let operation =
            bsl_search::lifecycle::Batch::new(&path, bsl_search::lifecycle::Reason::GraphReload);
        let context = operation.context();
        let started = std::time::Instant::now();
        let outcome = context.in_scope(|| {
            let ticket = self.take_claimed_ticket();
            // Carried from here to every way this build can end, its outcome included.
            let _carried = self.carry_ticket(ticket);
            let outcome = self.fused_cold_build(engine, source_path, observed_through, ticket);
            if let Err(failure) = &outcome {
                self.record_load_failure(false, failure.clone());
            }
            outcome
        });
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "graph_reload",
                "fused_cold_build",
                "owner",
                if outcome.is_ok() { "completed" } else { "refused" },
            )
            .with_counts(None, None, None, Some(started.elapsed().as_millis() as u64)),
        );
        operation.finish(outcome.as_ref().map_or_else(
            |failure| failure.lifecycle_outcome(),
            |_| bsl_search::lifecycle::Outcome::Completed,
        ));
        outcome
    }

    fn fused_cold_build(
        &self,
        engine: &mut SearchEngine,
        source_path: &Path,
        observed_through: u64,
        ticket: Option<super::debt::BuildTicket>,
    ) -> Result<Vec<bsl_search::FileKey>, LoadFailure> {
        self.clear_cold_build_ticker();
        let Some(workspace_root) = self.workspace_root.clone() else {
            return Err(LoadFailure::operation("fused build on a non-workspace graph"));
        };
        let generation =
            lock_recover(&self.inner).published.as_ref().map(|p| p.generation).unwrap_or(0) + 1;
        // The mandate the external claim fixed. Without it this publication discharged
        // nothing: a forced reload recorded before the boot took the slot stayed open, and the
        // drive that follows the publication started a second forced build for work this one
        // had already done.
        let observed_through = ticket.map_or(observed_through, |ticket| ticket.scan_cutoff);
        let forced_through = ticket.and_then(|ticket| ticket.forced_through);

        let source_path = source_path.to_path_buf();
        let built = loop {
            let mut sink = FusedChunkWriter::new(engine, source_path.clone(), self.lease.clone());
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                build_and_publish_graph_file(&workspace_root, generation, self, Some(&mut sink))
            }));
            let paused = sink.paused;
            let observation_outcome = if paused {
                bsl_search::lifecycle::Outcome::Interrupted
            } else {
                match &outcome {
                    Ok(Ok(_)) => bsl_search::lifecycle::Outcome::Completed,
                    Ok(Err(failure)) => {
                        sink.failure.as_ref().unwrap_or(failure).lifecycle_outcome()
                    }
                    Err(_) => bsl_search::lifecycle::Outcome::Interrupted,
                }
            };
            sink.finish(observation_outcome);
            match outcome {
                Ok(Ok(_)) if paused => {
                    stdx::read_gate::wait_until_open_tree(&workspace_root, &|| false);
                    continue;
                }
                Ok(Ok(value)) => break value,
                Ok(Err(_)) if paused => {
                    stdx::read_gate::wait_until_open_tree(&workspace_root, &|| false);
                    continue;
                }
                Ok(Err(failure)) => return Err(sink.failure.take().unwrap_or(failure)),
                Err(_) => return Err(LoadFailure::operation("fused graph build panicked")),
            }
        };
        let publication_id = built.prepared.publication_id();
        let unread_keys = built.prepared.declared_unread().unwrap_or_default().to_vec();
        let files = built.files;
        let xml_files = built.xml_files;
        if built.force_stale {
            tracing::warn!("fused graph build straddled a disk write; snapshot marked stale");
        }
        let recovery_through = ticket.map(|ticket| ticket.recovery_cutoff);
        let published_through = built.observed_through.unwrap_or(observed_through);
        install_failure(self.install_prepared_snapshot(
            built.prepared,
            Published {
                generation,
                fingerprint: built.fingerprint,
                stale: false,
                reload: ReloadState::Idle,
                force_stale: built.force_stale,
                search_roots: built.search_roots.clone(),
                observed_through: Some(published_through),
            },
            GraphStatus::Ready { files: built.files },
            // Whatever its ticket was admitted to answer. A fused build that ran forced
            // discharges the demand that made it forced, exactly like any other.
            forced_through,
            recovery_through,
            built.recovery,
        ))?;
        self.finish_cold_build_ticker();
        *lock_recover(&self.scan) = None;
        self.ensure_hub_roots(&built.scan_roots, built.physical_topology, built.declaration_epoch);
        // The fused sink just wrote every indexed document's context from THIS
        // build — nothing persisted predates it, so no whole-collection re-render.
        self.notify_graph_published(false);
        tracing::info!(
            files,
            xml_files,
            parsed_xml = xml_files,
            reprojected = files,
            affected_callers = 0,
            generation,
            fact_seq = observed_through,
            publication_id = publication_id.as_deref(),
            sponsors = ?ticket.map(|ticket| ticket.sponsors),
            "graph database build complete"
        );
        Ok(unread_keys)
    }

    /// After a successful (re)build, re-point the daemon's change hub at the build
    /// snapshot's scan roots. A topology reload that added or dropped an extension
    /// root would otherwise leave the hub watching the old universe — events in a
    /// new extension would never be delivered, and every consumer would coast on
    /// its reconcile interval. A no-op when the roots did not change.
    ///
    /// `declaration_epoch` is the age of the build's own snapshot. The freshness check
    /// below skips the common case of an overtaken build before anything is sent; the
    /// epoch covers the race the check cannot — passed its re-read, this build can still
    /// be overtaken between the check and the declaration — and the hub refuses one that
    /// speaks for an older composition (github#184).
    pub(super) fn ensure_hub_roots(
        &self,
        scan_roots: &[std::path::PathBuf],
        built_topology: u64,
        declaration_epoch: u64,
    ) {
        if !self.validate_workspace_scope() {
            return;
        }
        let (Some(hub), Some(root)) = (&self.change_hub, self.workspace_root.as_deref()) else {
            return;
        };
        // A slow build finishing after a newer topology reload must not roll the
        // shared hub back onto its older root set: re-derive the live topology
        // (config parse + discovery, no tree walk) and skip when this build's
        // snapshot is already superseded — the fresher build re-arms instead.
        let live = crate::graph::ProjectSnapshot::load_excluding(root, &self.cache_exclusions());
        if super::scan::topology_u64(&live.configs) != built_topology {
            tracing::info!("skipping hub re-arm: the built snapshot's topology is superseded");
            return;
        }
        // The exclusions travel with the roots: the same roots under a new `[source].exclude`
        // are a different coverage, and the live project is the one to be followed.
        if !hub.ensure_scope(
            &crate::change_hub::watch_targets_for_scoped(
                root,
                &{
                    let mut roots = scan_roots.to_vec();
                    roots.extend(live.semantic_dependency_roots());
                    roots
                },
                &live.user_excluded,
                live.auto_discover_extensions,
            ),
            &live.user_excluded,
            declaration_epoch,
        ) {
            tracing::warn!("graph rebuild could not re-arm the change hub onto new roots");
        }
    }

    /// Build (or rebuild) the database off-thread and publish it coherently.
    /// `is_reload` distinguishes the initial load (sets `Ready`, generation 1)
    /// from a drift-triggered reload (bumps the generation, keeps the old snapshot
    /// served on failure).
    pub(super) fn run_load(&self, is_reload: bool) {
        let path = self.graph_db_path().expect("workspace graph has a cache layout");
        let operation =
            bsl_search::lifecycle::Batch::new(&path, bsl_search::lifecycle::Reason::GraphReload);
        let context = operation.context();
        let started = std::time::Instant::now();
        let outcome = context.in_scope(|| self.run_load_inner(is_reload));
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "graph_reload",
                if is_reload { "workspace_drift" } else { "initial_load" },
                "owner",
                "finished",
            )
            .with_counts(None, None, None, Some(started.elapsed().as_millis() as u64)),
        );
        operation.finish(outcome);
    }

    fn run_load_inner(&self, is_reload: bool) -> bsl_search::lifecycle::Outcome {
        let Ok(_disk_read) = self.disk_gate.try_read() else {
            return self.record_load_failure(
                is_reload,
                LoadFailure::refused("workspace filesystem transaction is in progress"),
            );
        };
        self.clear_cold_build_ticker();
        if self.is_superseded() {
            return self.record_load_failure(
                is_reload,
                LoadFailure::new(
                    LoadFailureReason::Superseded,
                    super::types::SUPERSEDED_GRAPH_ERROR,
                ),
            );
        }
        let Some(workspace_root) = self.workspace_root.clone() else {
            return bsl_search::lifecycle::Outcome::Completed;
        };
        if !self.validate_workspace_scope() {
            return self.record_load_failure(
                is_reload,
                LoadFailure::operation("workspace cache scope changed before graph preparation"),
            );
        }
        if let Some(reason) = self.ownership_refusal() {
            return self.record_load_failure(
                is_reload,
                LoadFailure::new(LoadFailureReason::TransientRefusal, reason),
            );
        }
        // Nothing below opens the graph file before this process holds its access lock. The
        // wait has no deadline: the previous owner lets go once its reads are done.
        if !self.acquire_graph_access(true) {
            let failure = if self.lease_is_terminal() {
                lost_workspace_failure(self)
            } else {
                LoadFailure::new(
                    LoadFailureReason::TransientRefusal,
                    "this process does not hold the graph file's access lock",
                )
            };
            return self.record_load_failure(is_reload, failure);
        }
        // An interrupted writer's journal is finished by the new holder of the file before any
        // read-only handle opens it: the process that left it may have crashed mid-write.
        if let Some(path) = self.graph_db_path() {
            if let Err(error) = super::snapshot::recover_hot_journal(&path) {
                tracing::warn!(
                    path = %path.display(),
                    error = %format_args!("{error:#}"),
                    "the graph file's interrupted journal could not be recovered"
                );
                return self.record_load_failure(
                    is_reload,
                    LoadFailure::new(
                        LoadFailureReason::OperationError,
                        format!(
                            "the graph file's interrupted journal could not be recovered: {error:#}"
                        ),
                    ),
                );
            }
        }
        // The generation this build will carry. Only one load runs at a time (the
        // initial load, then at most one reload via the claim guard), so peeking the
        // current generation without reserving it is race-free; a failed build leaves
        // it unpublished and the next attempt reuses the same number.
        let generation =
            lock_recover(&self.inner).published.as_ref().map(|p| p.generation).unwrap_or(0) + 1;

        // The barrier a test uses to put a delivery in the window between the accepted claim
        // and the pre-scan below.
        #[cfg(test)]
        if let Some(hook) = self.post_claim_hook.clone() {
            hook(self);
        }

        // The mandate, as it was fixed at the admission. NOT re-derived here: a builder that
        // reads the current debts reconstructs a mandate nobody granted it — the facts on the
        // table now include everything delivered since the claim, and publishing a proof over
        // those retires credits this build never answered.
        //
        // A build with no ticket is one no admission point granted (a direct call in a test,
        // or the boot's own synchronous path); it falls back to reading the position now,
        // which is exactly what it was before tickets existed.
        // Every build carries one, and there is no path that reads the debts instead. A
        // caller that reached here without going through an admission point — the boot's own
        // synchronous entry, a test driving the loader directly — gets one minted here, ONCE,
        // before any disk is read. What must never exist is a later live re-read: that is the
        // whole defect the ticket removes.
        let ticket =
            self.take_claimed_ticket().unwrap_or_else(|| self.mint_direct_ticket(is_reload));
        let _carried = self.carry_ticket(Some(ticket));
        let observed_through = ticket.scan_cutoff;
        let forced_through = ticket.forced_through;
        let recovery_through = Some(ticket.recovery_cutoff);
        let force_project_reload = ticket.forced;

        // Try centralized PostgreSQL Graph Baseline + local overlay first when configured.
        // Falls back transparently to local SQLite cache/build if PG graph baseline is not
        // configured, not migrated, has no snapshot, or encounters structural XML drift.
        match self.try_publish_postgres_baseline(
            &workspace_root,
            generation,
            observed_through,
            forced_through,
            recovery_through,
        ) {
            PublishAttemptOutcome::Published => {
                return bsl_search::lifecycle::Outcome::Completed;
            }
            PublishAttemptOutcome::FallBack => {}
            PublishAttemptOutcome::Refused(failure) => {
                return self.record_load_failure(is_reload, failure);
            }
        }

        // On the initial load, reuse a cached build from a previous process run if it
        // still matches the workspace — turning a multi-minute rebuild into a stat
        // walk plus an open. A reload is skipped here: it only fires once drift has
        // been detected, so the on-disk file is known stale and must be rebuilt.
        if !force_project_reload && !is_reload {
            match self.try_publish_cached(&workspace_root, observed_through) {
                PublishAttemptOutcome::Published => {
                    return bsl_search::lifecycle::Outcome::Completed;
                }
                PublishAttemptOutcome::FallBack => {}
                PublishAttemptOutcome::Refused(failure) => {
                    return self.record_load_failure(is_reload, failure);
                }
            }
        }

        // Cached but drifted: serve the stale snapshot immediately and catch up through
        // the reload lifecycle (its failure path keeps the snapshot and flags
        // `reload="failed"`, unlike this initial load's `Failed`). The catch-up build
        // recomputes its own generation from the just-published revision.
        if !force_project_reload && !is_reload {
            match self.try_publish_stale_and_catch_up(&workspace_root) {
                PublishAttemptOutcome::Published => {
                    return bsl_search::lifecycle::Outcome::Completed;
                }
                PublishAttemptOutcome::FallBack => {}
                PublishAttemptOutcome::Refused(failure) => {
                    return self.record_load_failure(is_reload, failure);
                }
            }
        }

        // On reload, try the body-only fast path first: if only `.bsl` bodies changed
        // (signatures intact, nothing added/removed, no `.xml` drift) reproject just
        // those modules instead of the whole config. Only an unsafe plan requests a full projection.
        if !force_project_reload && is_reload {
            match self.try_incremental_reload(&workspace_root, generation, observed_through) {
                PublishAttemptOutcome::Published => {
                    return bsl_search::lifecycle::Outcome::Completed;
                }
                PublishAttemptOutcome::FallBack => {}
                PublishAttemptOutcome::Refused(failure) => {
                    return self.record_load_failure(is_reload, failure);
                }
            }
        }

        tracing::info!(
            ?workspace_root,
            is_reload,
            generation,
            fact_seq = observed_through,
            forced = force_project_reload,
            "graph owner entered the candidate preparation path"
        );
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            build_and_publish_graph_file(&workspace_root, generation, self, None)
        }));

        match outcome {
            Ok(Ok(built)) => {
                let PublishedBuild {
                    generation,
                    files,
                    xml_files,
                    fingerprint,
                    observed_through: built_observed_through,
                    force_stale,
                    scan_roots,
                    declaration_epoch,
                    physical_topology,
                    search_roots,
                    prepared,
                    recovery,
                } = built;
                let publication_id = prepared.publication_id();
                if force_stale {
                    tracing::warn!(
                        is_reload,
                        "graph build straddled a disk write; marking snapshot stale to force reload"
                    );
                }
                // Drop the stale scan cache *before* publishing so a concurrent
                // freshness check re-scans against the new snapshot rather than a
                // pre-reload cached fingerprint.
                *lock_recover(&self.scan) = None;
                let topology_changed;
                {
                    let inner = lock_recover(&self.inner);
                    // Only a WITNESSED transition (a previously published topology
                    // differing from this build's) requests the whole-collection
                    // re-render. `None` deliberately reads as unchanged: a cold
                    // build must keep the boot invariant that an early publish
                    // clears no pre-existing context marks — the offline-edit
                    // warm start is covered by the stale-adopt -> catch-up chain,
                    // which publishes the old topology first and transitions here.
                    topology_changed = inner
                        .published
                        .as_ref()
                        .is_some_and(|p| p.fingerprint.topology != fingerprint.topology);
                }
                if let Err(error) = install_failure(self.install_prepared_snapshot(
                    prepared,
                    Published {
                        generation,
                        fingerprint,
                        stale: false,
                        reload: ReloadState::Idle,
                        force_stale,
                        search_roots: search_roots.clone(),
                        observed_through: Some(built_observed_through.unwrap_or(observed_through)),
                    },
                    GraphStatus::Ready { files },
                    // The only path that runs under a forced reload. The fact was captured
                    // before the build, so a request arriving mid-build names a later one and
                    // stays outstanding.
                    forced_through,
                    recovery_through,
                    recovery,
                )) {
                    return self.record_load_failure(is_reload, error);
                }
                self.finish_cold_build_ticker();
                #[cfg(test)]
                if let Some(hook) = &self.publish_window_hook {
                    hook();
                }
                self.ensure_hub_roots(&scan_roots, physical_topology, declaration_epoch);
                self.notify_graph_published(topology_changed);
                tracing::info!(
                    files,
                    xml_files,
                    parsed_xml = xml_files,
                    reprojected = files,
                    affected_callers = 0,
                    generation,
                    is_reload,
                    fact_seq = observed_through,
                    publication_id = publication_id.as_deref(),
                    "graph database build complete"
                );
                bsl_search::lifecycle::Outcome::Completed
            }
            Ok(Err(e)) => {
                tracing::warn!("graph database build failed: {}", e.message);
                self.record_load_failure(is_reload, e)
            }
            Err(_) => {
                tracing::error!("graph database build panicked");
                self.record_load_failure(
                    is_reload,
                    LoadFailure::new(LoadFailureReason::OperationError, "builder panicked"),
                )
            }
        }
    }

    /// The body-only fast path for a reload. Eligible only when every drifted file is
    /// a `.bsl` whose signature hash still matches its persisted value, with nothing
    /// added/removed and no `.xml` drift — then no caller's resolution can have moved,
    /// so reprojecting just those modules yields a database byte-identical to a full
    /// rebuild. Patches the published file or a bounded private backup, then publishes
    /// `generation`. Structural ineligibility requests a full projection;
    /// an ownership refusal retains its classification for the load lifecycle.
    /// What the point-patch path did and why, for a test that has to know WHICH branch ran.
    ///
    /// Observation only: it records the decision the production gates already made, and no
    /// gate consults it. A test asserting a point rewrite must be able to tell a patch from a
    /// full rebuild that quietly replaced it, or it is asserting about the wrong path.
    fn note_incremental(&self, outcome: &'static str) -> PublishAttemptOutcome {
        tracing::info!(
            graph_operation = "unsafe_incremental",
            reason_code = outcome,
            "incremental plan requires a full projection"
        );
        if let Some(context) = bsl_search::lifecycle::Context::current() {
            context.graph_event(
                bsl_search::lifecycle::GraphObservation::new(
                    "incremental_reload",
                    outcome,
                    "plan",
                    "unsafe_incremental",
                )
                .with_category("full_projection_required"),
            );
        }
        #[cfg(test)]
        lock_recover(&self.incremental_decisions).push(outcome);
        PublishAttemptOutcome::FallBack
    }

    fn try_publish_postgres_baseline(
        &self,
        workspace_root: &Path,
        generation: u64,
        observed_through: u64,
        forced_through: Option<u64>,
        recovery_through: Option<u64>,
    ) -> PublishAttemptOutcome {
        if std::env::var("BSL_GRAPH_PG_BASELINE").ok().as_deref() == Some("0") {
            return PublishAttemptOutcome::FallBack;
        }
        let Ok(model_project) = crate::project::at(workspace_root) else {
            return PublishAttemptOutcome::FallBack;
        };
        let baseline_cfg = &model_project.config.search.baseline;
        if baseline_cfg.backend != project_model::SearchBaselineBackend::Postgres
            || !baseline_cfg.postgres.is_configured()
        {
            return PublishAttemptOutcome::FallBack;
        }
        let resolved = match project_model::resolve_postgres_url(
            &baseline_cfg.postgres,
            project_model::PostgresAccessMode::Reader,
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                tracing::debug!(%error, "PG graph baseline reader credentials unavailable; falling back to local SQLite");
                return PublishAttemptOutcome::FallBack;
            }
        };
        let pool_max = bsl_search::postgres_pool_max().unwrap_or(2);
        let adapter = match bsl_search::PostgresGraphBaselineAdapter::new(
            &resolved.url,
            baseline_cfg.postgres.schema.as_deref().unwrap_or("public"),
            Some(pool_max),
        ) {
            Ok(adapter) => adapter,
            Err(error) => {
                tracing::debug!(%error, "could not connect PG graph baseline pool; falling back to local SQLite");
                return PublishAttemptOutcome::FallBack;
            }
        };
        if let Err(error) = adapter.verify_ready() {
            tracing::debug!(%error, "PG graph baseline schema not ready; falling back to local SQLite");
            return PublishAttemptOutcome::FallBack;
        }
        let branch = project_model::current_git_branch(workspace_root);
        let commit = project_model::current_git_commit(workspace_root);
        let snapshot = match adapter.resolve_snapshot(branch.as_deref(), commit.as_deref(), None) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                tracing::debug!(
                    "no published PG graph baseline snapshot found; falling back to local SQLite"
                );
                return PublishAttemptOutcome::FallBack;
            }
            Err(error) => {
                tracing::debug!(%error, "failed resolving PG graph baseline snapshot; falling back to local SQLite");
                return PublishAttemptOutcome::FallBack;
            }
        };

        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let Some(fp) = self.fingerprint_of(&universe.stats, &project) else {
            return PublishAttemptOutcome::FallBack;
        };
        let overlay = match crate::graph_pg_overlay::build_pg_graph_overlay(
            &adapter,
            &snapshot,
            &project,
            &universe,
            fp,
            GRAPH_BUILD_BATCH,
        ) {
            Ok(crate::graph_pg_overlay::PgOverlayOutcome::Ready(overlay)) => *overlay,
            Ok(crate::graph_pg_overlay::PgOverlayOutcome::Fallback(reason)) => {
                tracing::info!(
                    %reason,
                    snapshot_id = %snapshot.snapshot_id,
                    "PG graph baseline overlay fell back to local SQLite build"
                );
                return PublishAttemptOutcome::FallBack;
            }
            Err(error) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    snapshot_id = %snapshot.snapshot_id,
                    "PG graph baseline overlay construction failed; falling back to local SQLite build"
                );
                return PublishAttemptOutcome::FallBack;
            }
        };

        let overlay_files = overlay.masked_files.len();
        let snapshot_id = snapshot.snapshot_id.clone();
        let backend = crate::graph_pg_overlay::PgGraphBackend::new(adapter, snapshot, overlay);
        let files = universe.files.len();
        let force_stale = !universe.clean();
        *lock_recover(&self.scan) = None;
        let topology_changed = lock_recover(&self.inner)
            .published
            .as_ref()
            .is_some_and(|p| p.fingerprint.topology != fp.topology);
        let enumerated: std::collections::HashSet<bsl_search::FileKey> = project
            .search_roots
            .as_ref()
            .map(|roots| universe.stats.iter().filter_map(|stat| stat.key(roots)).collect())
            .unwrap_or_default();
        let empty_unread: [bsl_search::FileKey; 0] = [];
        let recovery = self.recovery_proof_with_roots(
            generation,
            Some(&empty_unread[..]),
            crate::graph::snapshot::RecoveryCoverage::WalkedKeys {
                scope: crate::graph::snapshot::recovery_scope_of(&project),
                enumerated: &enumerated,
                complete: universe.clean(),
                straddled: force_stale,
            },
            project.search_roots.as_ref(),
        );
        let prepared = PreparedSnapshotPool::from_pg_overlay(backend, generation, fp, force_stale);
        if let Err(error) = install_failure(self.install_prepared_snapshot(
            prepared,
            Published {
                generation,
                fingerprint: fp,
                stale: false,
                reload: ReloadState::Idle,
                force_stale,
                search_roots: project.search_roots.clone(),
                observed_through: Some(observed_through),
            },
            GraphStatus::Ready { files },
            forced_through,
            recovery_through,
            recovery,
        )) {
            return PublishAttemptOutcome::Refused(error);
        }
        self.finish_cold_build_ticker();
        self.ensure_hub_roots(
            &project.scan_roots,
            super::scan::topology_u64(&project.configs),
            project.declaration_epoch,
        );
        self.notify_graph_published(topology_changed);
        tracing::info!(
            snapshot_id = %snapshot_id,
            files,
            overlay_files,
            generation,
            "published PostgreSQL graph baseline with local overlay"
        );
        PublishAttemptOutcome::Published
    }

    fn try_incremental_reload(
        &self,
        workspace_root: &Path,
        generation: u64,
        observed_through: u64,
    ) -> PublishAttemptOutcome {
        let started = std::time::Instant::now();
        tracing::info!(generation, fact_seq = observed_through, "graph incremental reload started");
        if lock_recover(&self.pending_candidate).is_some() {
            tracing::info!(
                graph_operation = "pending_candidate_resume",
                "resuming the existing private candidate through the graph owner"
            );
            return PublishAttemptOutcome::FallBack;
        }
        let db_path = self.graph_db_path().expect("workspace graph has cache layout");
        // Every read of the published build below names the generation this first one saw,
        // and none holds a handle across the scans and analysis between them.
        let wait = super::BACKGROUND_READ_WAIT;
        let Ok((base, stored_fp, stored_module_total)) = self.store.read(None, wait, |snapshot| {
            (
                snapshot.generation,
                snapshot.graph.stored_fingerprints(),
                snapshot.graph.file_count_strict(),
            )
        }) else {
            return self.note_incremental("published_graph_unavailable");
        };
        let Ok(stored_module_total) = stored_module_total else {
            return self.note_incremental("missing_published_module_total");
        };
        // Empty fingerprints are valid only for a current-schema publication that
        // explicitly records zero modules. GraphDb::open has already rejected older
        // schemas; nonempty published module totals retain the legacy-cache fallback.
        if stored_fp.is_empty() && stored_module_total != 0 {
            return self.note_incremental("no_stored_fingerprints"); // older build → full rebuild
        }
        // ONE project snapshot and ONE scanned universe serve the eligibility diff,
        // the profile recompute, the pre-fingerprint and the patch, so neither a
        // config edit nor a file landing mid-operation can hand two passes two
        // different trees. Only the straddle check walks again.
        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        if !project.semantic_dependency_roots().is_empty() {
            // An owner outside the graph's file keys can affect every caller's projection.
            return self.note_incremental("semantic_owner_dependencies");
        }
        // A topology change re-shapes visibility for ANY module even when only
        // `.bsl` bodies drifted on disk — never body-patch across it.
        let platform_help_fp = self.platform_help_fingerprint();
        match self.store.read(Some(base), wait, |snapshot| snapshot.graph.freshness_token()) {
            Ok(Ok((_, stored_token, _)))
                if stored_token.topology == project.portable_topology
                    && stored_token.platform_help == platform_help_fp => {}
            Err(_) => return self.note_incremental("published_graph_moved"),
            Ok(Ok((_, stored_token, _))) if stored_token.platform_help != platform_help_fp => {
                return self.note_incremental("platform_help_changed");
            }
            _ => return self.note_incremental("topology_moved"),
        }
        let pre = crate::graph::universe::ScannedUniverse::scan_project(&project);
        // Before the diff, not inside the bracket: a diff against a short scan reads
        // hidden files as removals, and an unreadable EMPTY subtree does not move the
        // stats at all — the diff cannot see incompleteness, only the verdict can.
        if !pre.clean() {
            tracing::info!("incremental reload: incomplete workspace scan; full rebuild");
            return self.note_incremental("incomplete_scan");
        }
        // The ticket cutoff is the fact frontier this publication may discharge, not the
        // coherence window. Events that arrived before this authoritative pre-scan are already
        // represented by `pre`; start the ABA window before the first analyzer read instead.
        let coherence_cutoff = self.observation();
        let mut incremental_coherence = Some(BuildCoherence {
            cursor: self
                .change_hub
                .as_ref()
                .map(|hub| crate::change_hub::CursorLease::new(hub.clone())),
            cutoff: coherence_cutoff,
        });
        // A symlink target outside every registered root is retained under the
        // walked spelling during a full build. The point patch receives canonical
        // paths from the analyzer, so it cannot safely reconstruct that alias map;
        // let the full writer use the exact SourceSet projection instead.
        if project.search_roots.as_ref().is_some_and(|roots| {
            pre.stats.iter().any(|stat| roots.key_of_path(&stat.canonical).is_none())
        }) {
            tracing::info!("incremental reload: external symlink target needs a full rebuild");
            return self.note_incremental("external_symlink_target");
        }
        let Some(diff) = super::scan::classify_changes_with_roots(
            &stored_fp,
            &pre.stats,
            project.search_roots.as_ref(),
        ) else {
            return self.note_incremental("unresolved_removed_key");
        };
        let bsl_added =
            diff.added.iter().filter(|p| project_model::is_bsl_source_path(Path::new(p))).count();
        let bsl_removed =
            diff.removed.iter().filter(|p| project_model::is_bsl_source_path(Path::new(p))).count();
        let bsl_modified = diff
            .modified
            .iter()
            .filter(|p| project_model::is_bsl_source_path(Path::new(p)))
            .count();
        let trigger = match (bsl_added, bsl_removed, bsl_modified, diff.modified.len()) {
            (0, 0, 0, 0) if diff.added.is_empty() && diff.removed.is_empty() => {
                "touch_or_empty_diff"
            }
            (added, 0, 0, _) if added > 0 => "bsl_added",
            (0, removed, 0, _) if removed > 0 => "bsl_removed",
            (0, 0, modified, _) if modified > 0 => "bsl_modified",
            (0, 0, 0, _) => "xml_only_delta",
            _ => "mixed_source_delta",
        };
        let relative_paths = |paths: &[String]| {
            paths
                .iter()
                .map(|path| {
                    relative_event_path(
                        Path::new(path),
                        workspace_root,
                        project.search_roots.as_ref(),
                    )
                })
                .collect::<Vec<_>>()
        };
        tracing::info!(
            generation,
            fact_seq = observed_through,
            trigger,
            added_paths = ?relative_paths(&diff.added),
            removed_paths = ?relative_paths(&diff.removed),
            modified_paths = ?relative_paths(&diff.modified),
            "graph workspace changes classified"
        );

        let Ok(stored_sig) =
            self.store.read(Some(base), wait, |snapshot| snapshot.graph.stored_sig_hashes())
        else {
            return self.note_incremental("published_graph_moved");
        };

        // Filter out XML modifications whose semantic structure is unchanged (<Version>, <Comment>, etc.)
        let mut changed_bsl = Vec::new();
        let mut added_or_removed_bsl = Vec::new();
        let mut metadata_paths = Vec::new();
        let mut xml_observations = Vec::new();
        for path_str in &diff.modified {
            let path = PathBuf::from(path_str);
            if bsl_conventions::str_has_extension(path_str, bsl_conventions::XML_EXTENSION) {
                let key =
                    project.search_roots.as_ref().and_then(|roots| pre.key_for_path(roots, &path));
                let current_sig = super::scan::xml_semantic_hash_file(&path).map(|h| {
                    u64::from_le_bytes(h[..8].try_into().expect("blake3 hash >= 8 bytes"))
                });
                xml_observations.push((path.clone(), current_sig));
                let stored_s = key.as_ref().and_then(|k| stored_sig.get(k)).copied().flatten();
                if current_sig.is_some() && current_sig == stored_s {
                    // Semantic no-op: version/comment/formatting edit in XML
                } else {
                    metadata_paths.push(path);
                }
            } else if project_model::is_metadata_path(&path) {
                metadata_paths.push(path);
            } else if project_model::is_bsl_source_path(&path) {
                changed_bsl.push(path_str.clone());
            }
        }
        for path_str in &diff.added {
            let path = PathBuf::from(path_str);
            if bsl_conventions::str_has_extension(path_str, bsl_conventions::XML_EXTENSION) {
                let hash = super::scan::xml_semantic_hash_file(&path).map(|h| {
                    u64::from_le_bytes(h[..8].try_into().expect("blake3 hash >= 8 bytes"))
                });
                xml_observations.push((path.clone(), hash));
                metadata_paths.push(path);
            } else if project_model::is_metadata_path(&path) {
                metadata_paths.push(path);
            } else if project_model::is_bsl_source_path(&path) {
                added_or_removed_bsl.push(path_str.clone());
            }
        }
        for path_str in &diff.removed {
            let path = PathBuf::from(path_str);
            if bsl_conventions::str_has_extension(path_str, bsl_conventions::XML_EXTENSION) {
                xml_observations.push((path.clone(), None));
                metadata_paths.push(path);
            } else if project_model::is_metadata_path(&path) {
                metadata_paths.push(path);
            } else if project_model::is_bsl_source_path(&path) {
                added_or_removed_bsl.push(path_str.clone());
            }
        }
        let (owner_ids, form_paths) = if metadata_paths.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            match crate::graph_db::local_metadata_delta(&project, &pre, &db_path, &metadata_paths) {
                Ok(Some(delta)) => delta,
                Ok(None) => return self.note_incremental("global_or_unsupported_xml_delta"),
                Err(error) => {
                    tracing::warn!(error = %error, "incremental metadata owner lookup failed");
                    return self.note_incremental("metadata_owner_lookup_failed");
                }
            }
        };
        changed_bsl.extend(added_or_removed_bsl);
        changed_bsl.sort();
        let drifted_bsl_paths: Vec<PathBuf> = changed_bsl.iter().map(PathBuf::from).collect();
        let current_changed_paths: Vec<PathBuf> = drifted_bsl_paths
            .iter()
            .filter(|path| pre.files.iter().any(|(_, current)| current == *path))
            .cloned()
            .collect();

        // Recompute each modified module's profile and partition into body-only
        // (signature unchanged) and signature-changed.
        let profiles = if current_changed_paths.is_empty() {
            rustc_hash::FxHashMap::default()
        } else {
            match crate::graph_db::recompute_module_profiles_aliased(
                &project,
                &pre.files,
                &current_changed_paths,
                &pre.walked_aliases(),
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::warn!("incremental reload: profile recompute failed: {e}");
                    return self.note_incremental("profile_recompute_failed");
                }
            }
        };
        let mut sig_changed: Vec<(String, &crate::graph_db::ModuleProfile)> = Vec::new();
        let mut removed_profiles = Vec::new();
        for p in &drifted_bsl_paths {
            let key = p.to_string_lossy().into_owned();
            if !current_changed_paths.contains(p) {
                removed_profiles.push((key, crate::graph_db::ModuleProfile::removed()));
                continue;
            }
            let Some(profile) = profiles.get(&key) else {
                return self.note_incremental("no_recomputed_profile");
            };
            // The diff and this lookup use the same scan's walked alias and durable key.
            let stored_key =
                project.search_roots.as_ref().and_then(|roots| pre.key_for_path(roots, p));
            match stored_key.as_ref().and_then(|key| stored_sig.get(key)) {
                Some(Some(stored)) if *stored == profile.sig_hash => {} // body-only
                Some(Some(_)) | None => sig_changed.push((key, profile)),
                // A module the last full build could not READ has no stored signature, so a
                // modification to it can never be a body-only patch.
                Some(None) => return self.note_incremental("no_stored_signature"),
            }
        }
        sig_changed.extend(removed_profiles.iter().map(|(path, profile)| (path.clone(), profile)));

        // A signature change is handled by the caller-delta path: reproject the changed
        // module PLUS its resolved callers, when caller-delta-safe (no new resolvable
        // name). Otherwise fall back to a full rebuild.
        let mut changed_paths = drifted_bsl_paths.clone();
        if !sig_changed.is_empty() {
            let refs: Vec<(&str, &crate::graph_db::ModuleProfile)> =
                sig_changed.iter().map(|(f, p)| (f.as_str(), *p)).collect();
            let plan = self
                .store
                .read(Some(base), wait, |snapshot| {
                    snapshot.graph.caller_delta_plan(&refs, project.search_roots.as_ref())
                })
                .map_err(anyhow::Error::from)
                .and_then(|plan| plan);
            match plan {
                Ok(Some(callers)) => {
                    for c in callers {
                        if !changed_paths.contains(&c) {
                            changed_paths.push(c);
                        }
                    }
                }
                Ok(None) => {
                    tracing::info!(
                        "incremental reload: signature change not caller-delta-safe; full rebuild"
                    );
                    return self.note_incremental("caller_delta_not_safe");
                }
                Err(e) => {
                    tracing::warn!("incremental reload: caller-delta plan failed: {e}");
                    return self.note_incremental("caller_delta_failed");
                }
            }
        }

        if let Some(context) = bsl_search::lifecycle::Context::current() {
            context.graph_event(
                bsl_search::lifecycle::GraphObservation::new(
                    "incremental_reload",
                    trigger,
                    "plan",
                    "candidate_ready",
                )
                .with_counts(
                    Some(diff.modified.len() as u64),
                    Some(changed_paths.len() as u64),
                    Some(crate::graph_db::PATCH_SQL_BUDGET.as_millis() as u64),
                    Some(started.elapsed().as_millis() as u64),
                )
                .with_category("graph_patch"),
            );
        }

        // Bracket the patch with the shared pre-scan and a fresh post-scan,
        // mirroring the full build's straddle detection: a write landing after the
        // pre-scan marks the snapshot stale.
        let Some(fp_pre) = self.fingerprint_of(&pre.stats, &project) else {
            tracing::info!(
                "incremental reload: portable file key or content hash unavailable; full rebuild"
            );
            return self.note_incremental("incomplete_portable_fingerprint");
        };
        // The patch is written into the database on disk — not necessarily the one served, when
        // an earlier install was refused after its write — so its base is read off the file.
        // Held while the patch is computed from the live file, and let go before the write
        // waits for every use of that file to end.
        let Ok(file_use) = self.store.use_file() else {
            return PublishAttemptOutcome::Refused(LoadFailure::new(
                LoadFailureReason::Superseded,
                super::types::SUPERSEDED_GRAPH_ERROR,
            ));
        };
        let mut file_use = Some(file_use);
        let base_publication = match publication_base(&db_path) {
            Ok(base) => base,
            Err(error) => return PublishAttemptOutcome::Refused(error),
        };
        let plan = PatchPlan {
            base: base_publication.clone(),
            target: fp_pre,
            changed: {
                let mut changed = changed_paths.clone();
                changed.sort();
                changed
            },
        };
        let built_at = chrono::Utc::now().to_rfc3339();
        #[cfg(test)]
        if let Some(hook) = lock_recover(&self.after_profile_hook).take() {
            hook(self);
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let patch = match crate::graph_db::compute_body_patch_with_metadata(
                &project,
                &pre,
                &db_path,
                &changed_paths,
                &metadata_paths,
                &owner_ids,
                &form_paths,
                &xml_observations,
                Some(&profiles),
                GRAPH_BUILD_BATCH,
            ) {
                Ok(patch) => patch,
                Err(err) => match crate::graph_db::incremental_fallback_reason(&err) {
                    Some(reason) => return Ok(std::ops::ControlFlow::Break(reason)),
                    None => return Err(LoadFailure::operation(err)),
                },
            };
            let post_project = crate::graph::ProjectSnapshot::load_excluding(
                workspace_root,
                &self.cache_exclusions(),
            );
            let post = crate::graph::universe::ScannedUniverse::scan_project(&post_project);
            let fp_post = self.fingerprint_of(&post.stats, &post_project).ok_or_else(|| {
                LoadFailure::operation("incomplete post-scan portable fingerprint")
            })?;
            // `pre.clean()` is guaranteed above; it stays in the formula so the two decisions
            // cannot drift apart if the gate ever moves. A hub delivery after the analyzer
            // started is the ABA window: the changed bytes may have been observed and then
            // restored before the post-scan.
            let hub_moved = self.observation() > coherence_cutoff;
            let hub_unhealthy = self.change_hub.as_ref().is_some_and(|hub| {
                !matches!(
                    hub.health_for(lock_recover(&self.hub_cursor).peek()),
                    crate::change_hub::Health::Healthy
                )
            });
            let force_stale = publish_force_stale(fp_pre, fp_post, pre.clean(), post.clean())
                || hub_moved
                || hub_unhealthy;
            // The reads of the file end here: the write below holds new ones back and waits for
            // the ones in flight.
            drop(file_use.take());
            let meta = crate::graph_db::GraphMeta {
                revision: generation,
                fingerprint: fp_pre,
                files: 0,
                built_at,
                publication_id: self.next_publication_id(),
            };
            #[cfg(test)]
            let injected_budget =
                self.inject_patch_budget_once.swap(false, std::sync::atomic::Ordering::SeqCst);
            let retry_budget = self.patch_was_overrun(&plan);
            if force_stale || retry_budget {
                if retry_budget {
                    tracing::info!(
                        graph_operation = "retry_budget",
                        "continuing the same incremental plan on a private candidate"
                    );
                    if let Some(context) = bsl_search::lifecycle::Context::current() {
                        context.graph_event(
                            bsl_search::lifecycle::GraphObservation::new(
                                "incremental_reload",
                                "sql_budget",
                                "plan_retry",
                                "private_candidate",
                            )
                            .with_counts(
                                Some(plan.changed.len() as u64),
                                Some(patch.reprojected_modules() as u64),
                                Some(crate::graph_db::PATCH_SQL_BUDGET.as_millis() as u64),
                                Some(started.elapsed().as_millis() as u64),
                            )
                            .with_category("budget_retry"),
                        );
                    }
                }
                let application = apply_patch_candidate(
                    self,
                    &project,
                    &pre,
                    &patch,
                    &meta,
                    &db_path,
                    &plan,
                    incremental_coherence.take().expect("incremental coherence is available"),
                )?;
                let PatchApplication {
                    modules,
                    reprojected,
                    generation,
                    fingerprint,
                    force_stale,
                    observed_through: candidate_frontier,
                    pause,
                } = application;
                let prepared = open_installed_replacement(
                    self,
                    generation,
                    fingerprint,
                    force_stale,
                    &db_path,
                    pause,
                )?;
                let rewritten: std::collections::HashSet<bsl_search::FileKey> = project
                    .search_roots
                    .as_ref()
                    .map(|roots| {
                        changed_paths
                            .iter()
                            .filter_map(|path| pre.key_for_path(roots, path))
                            .collect()
                    })
                    .unwrap_or_default();
                let recovery = self.recovery_proof_with_roots(
                    generation,
                    prepared.declared_unread(),
                    crate::graph::snapshot::RecoveryCoverage::PatchedKeys { rewritten: &rewritten },
                    project.search_roots.as_ref(),
                );
                return Ok::<_, LoadFailure>(std::ops::ControlFlow::Continue((
                    modules,
                    reprojected,
                    fingerprint,
                    force_stale,
                    candidate_frontier.unwrap_or(observed_through),
                    generation,
                    prepared,
                    recovery,
                )));
            }
            let pause = match self.store.pause_for_replacement(INSTALL_READERS_WAIT) {
                super::snapshot::Pausing::Paused(pause) => pause,
                super::snapshot::Pausing::ReadersBusy => {
                    return Err(LoadFailure::new(
                        LoadFailureReason::TransientRefusal,
                        "a graph read outlasted the installation wait; the patch is prepared \
                         again on the next reload",
                    ));
                }
                super::snapshot::Pausing::Retired => return Err(lost_workspace_failure(self)),
            };
            #[cfg(test)]
            let sql_budget = if injected_budget {
                std::time::Duration::ZERO
            } else {
                crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST
            };
            #[cfg(not(test))]
            let sql_budget = crate::graph_db::PATCH_SQL_BUDGET;
            let in_place = write_patch_in_place(
                self,
                &project,
                &pre,
                &patch,
                &meta,
                force_stale,
                &db_path,
                &plan,
                coherence_cutoff,
                sql_budget,
                pause,
                &mut incremental_coherence,
            );
            let application = match in_place {
                Ok(result) => result,
                Err(error)
                    if error.reason == LoadFailureReason::TransientRefusal
                        && self.observation() > coherence_cutoff
                        && incremental_coherence.is_some() =>
                {
                    let coherence = incremental_coherence
                        .take()
                        .expect("incremental coherence was checked above");
                    apply_patch_candidate(
                        self, &project, &pre, &patch, &meta, &db_path, &plan, coherence,
                    )?
                }
                Err(error) => return Err(error),
            };
            let PatchApplication {
                modules,
                reprojected,
                generation,
                fingerprint,
                force_stale,
                observed_through: candidate_frontier,
                pause,
            } = application;
            let prepared = open_installed_replacement(
                self,
                generation,
                fingerprint,
                force_stale,
                &db_path,
                pause,
            )?;
            // A point patch re-projected exactly what it was given. It proves nothing about
            // absence and nothing about the rest of the tree: it never looked there.
            let rewritten: std::collections::HashSet<bsl_search::FileKey> = project
                .search_roots
                .as_ref()
                .map(|roots| {
                    changed_paths.iter().filter_map(|path| pre.key_for_path(roots, path)).collect()
                })
                .unwrap_or_default();
            let recovery = self.recovery_proof_with_roots(
                generation,
                prepared.declared_unread(),
                crate::graph::snapshot::RecoveryCoverage::PatchedKeys { rewritten: &rewritten },
                project.search_roots.as_ref(),
            );
            Ok::<_, LoadFailure>(std::ops::ControlFlow::Continue((
                modules,
                reprojected,
                fingerprint,
                force_stale,
                candidate_frontier.unwrap_or(observed_through),
                generation,
                prepared,
                recovery,
            )))
        }));

        match outcome {
            Ok(Ok(std::ops::ControlFlow::Break(reason))) => self.note_incremental(reason),
            Ok(Ok(std::ops::ControlFlow::Continue((
                files,
                reprojected,
                fp,
                force_stale,
                publication_frontier,
                generation,
                prepared,
                recovery,
            )))) => {
                let publication_id = prepared.publication_id();
                let removed = bsl_removed;
                if force_stale {
                    tracing::warn!(
                        "incremental reload straddled a disk write; marking snapshot stale"
                    );
                }
                *lock_recover(&self.scan) = None;
                if let Err(error) = install_failure(self.install_prepared_snapshot(
                    prepared,
                    Published {
                        generation,
                        fingerprint: fp,
                        stale: false,
                        reload: ReloadState::Idle,
                        force_stale,
                        search_roots: project.search_roots.clone(),
                        observed_through: Some(publication_frontier),
                    },
                    GraphStatus::Ready { files },
                    // An incremental reload never runs under a forced reload, so it answers
                    // no recovery cutoff either: what it proves it proves by coverage.
                    None,
                    None,
                    recovery,
                )) {
                    return match error.reason {
                        LoadFailureReason::TransientRefusal
                        | LoadFailureReason::Superseded
                        | LoadFailureReason::Released => PublishAttemptOutcome::Refused(error),
                        LoadFailureReason::OperationError => PublishAttemptOutcome::Refused(error),
                    };
                }
                #[cfg(test)]
                lock_recover(&self.incremental_decisions).push("published");
                // The body-only gate proved the stored topology unchanged.
                self.notify_graph_published(false);
                tracing::info!(
                    files,
                    generation,
                    xml_files = pre
                        .stats
                        .iter()
                        .filter(|stat| bsl_conventions::str_has_extension(
                            &stat.path,
                            bsl_conventions::XML_EXTENSION
                        ))
                        .count(),
                    parsed_xml = xml_observations.iter().filter(|(_, hash)| hash.is_some()).count(),
                    trigger,
                    reprojected,
                    added = bsl_added,
                    modified = bsl_modified,
                    affected_callers = reprojected.saturating_sub(current_changed_paths.len()),
                    removed,
                    fact_seq = observed_through,
                    publication_id = publication_id.as_deref(),
                    graph_operation = "patched",
                    "graph incremental reload complete"
                );
                PublishAttemptOutcome::Published
            }
            Ok(Err(e)) => {
                tracing::warn!(
                    reason_code = "patch_operation_failed",
                    graph_operation = "unsafe_incremental",
                    error = %e.message,
                    "incremental reload could not prove a safe patch"
                );
                match e.reason {
                    LoadFailureReason::TransientRefusal
                    | LoadFailureReason::Superseded
                    | LoadFailureReason::Released => PublishAttemptOutcome::Refused(e),
                    LoadFailureReason::OperationError => PublishAttemptOutcome::Refused(e),
                }
            }
            Err(payload) => {
                let panic_message = payload
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| payload.downcast_ref::<&str>().copied())
                    .unwrap_or("non-string panic");
                tracing::error!(
                    reason_code = "patch_panicked",
                    graph_operation = "unsafe_incremental",
                    panic = panic_message,
                    "incremental reload panicked"
                );
                self.note_incremental("patch_panicked")
            }
        }
    }

    /// Publish an existing on-disk build instead of rebuilding, when it is still a
    /// valid, current, non-straddled match for the workspace.
    pub(super) fn try_publish_cached(
        &self,
        workspace_root: &Path,
        observed_through: u64,
    ) -> PublishAttemptOutcome {
        if self.is_superseded() {
            return PublishAttemptOutcome::Refused(LoadFailure::new(
                LoadFailureReason::Superseded,
                super::types::SUPERSEDED_GRAPH_ERROR,
            ));
        }
        let inspected = match self
            .inspect_unpublished(|graph| (graph.freshness_token(), graph.files().unwrap_or(0)))
        {
            Ok(inspected) => inspected,
            Err(error) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "cached graph database cannot be reused"
                );
                return PublishAttemptOutcome::FallBack;
            }
        };
        let ((revision, fingerprint, force_stale), files) = match inspected {
            (Ok(token), files) => (token, files),
            (Err(error), _) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "cached graph database has no valid freshness token; rebuilding"
                );
                return PublishAttemptOutcome::FallBack;
            }
        };
        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        // The cached graph remembers which stat identity each of its hashes was read under; a
        // file whose identity has not moved since then is not read again to prove it.
        if let Some(roots) = project.search_roots.as_ref() {
            if let Ok(observations) =
                self.inspect_unpublished(|graph| graph.stored_observations(roots))
            {
                super::content_hash::seed(observations);
            }
        }
        let now = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let Some(fp_now) = self.fingerprint_of(&now.stats, &project) else {
            tracing::warn!(
                "cached graph database cannot be checked: project roots are unavailable or a scanned file has no registered key; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        };
        if force_stale {
            tracing::warn!(
                "cached graph database was marked incomplete or changed during publication; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        }
        if !now.clean() {
            tracing::warn!(
                "cached graph database cannot be declared current: source scan is incomplete or unreadable; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        }
        if fingerprint.topology != fp_now.topology {
            tracing::warn!(
                stored = fingerprint.topology,
                current = fp_now.topology,
                "cached graph database was built for a different project composition; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        }
        if fingerprint.platform_help != fp_now.platform_help {
            tracing::warn!(
                stored = fingerprint.platform_help,
                current = fp_now.platform_help,
                "cached graph database was built for a different platform-help snapshot; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        }
        if fingerprint.files != fp_now.files {
            tracing::warn!(
                stored = fingerprint.files,
                current = fp_now.files,
                "cached graph database has changed source contents; rebuilding"
            );
            return PublishAttemptOutcome::FallBack;
        }
        if !cache_is_reusable(force_stale, fingerprint, fp_now, now.clean()) {
            tracing::warn!("cached graph database freshness check failed; rebuilding");
            return PublishAttemptOutcome::FallBack;
        }
        let prepared = match self.prepare_snapshot_pool(revision, fingerprint, force_stale) {
            Ok(prepared) => prepared,
            Err(SnapshotPrepareError::Open(error)) => {
                tracing::warn!(
                    error = %format_args!("{error:#}"),
                    "cached graph snapshot could not be prepared; rebuilding"
                );
                return PublishAttemptOutcome::FallBack;
            }
            Err(error @ SnapshotPrepareError::Changed) => {
                let error = prepare_failure(error);
                return PublishAttemptOutcome::Refused(error);
            }
        };
        // The grant this path may give back, read while the graph still reads as loading and no
        // other claim is legal: still in the slot on the boot's path, and nothing at all on the
        // lazy one, whose builder took its ticket and carries it.
        let own_claim = lock_recover(&self.inner).claimed.map(|ticket| ticket.claim);

        // A cache served as it stands proves nothing fresh: it read nothing, walked nothing
        // for this publication, and may retire no obligation.
        let recovery = self.recovery_proof_with_roots(
            revision,
            prepared.declared_unread(),
            crate::graph::snapshot::RecoveryCoverage::None,
            project.search_roots.as_ref(),
        );
        *lock_recover(&self.scan) = None;
        if let Err(error) = install_failure(self.install_prepared_snapshot(
            prepared,
            Published {
                generation: revision,
                fingerprint,
                stale: false,
                reload: ReloadState::Idle,
                force_stale: false,
                search_roots: project.search_roots.clone(),
                observed_through: Some(observed_through),
            },
            GraphStatus::Ready { files },
            // Serving a cached build discharges no forced reload: it publishes the
            // state already on disk, not a rebuild of the newly declared configuration.
            None,
            None,
            recovery,
        )) {
            return PublishAttemptOutcome::Refused(error);
        }
        // The claim this path was granted has done its work: the cache is published and no
        // builder will take the ticket. Left in the slot it reads as a build in flight for the
        // rest of the generation, and every decision — retry, comparison, and the recovery
        // probe this publication's own unread metadata asks for — returns early on it.
        self.release_unused_claim(own_claim);
        // Exact fingerprint match (files AND topology): the persisted search
        // contexts were rendered against this same workspace state.
        self.notify_graph_published(false);
        tracing::info!(files, revision, "reused cached graph database (workspace unchanged)");
        PublishAttemptOutcome::Published
    }

    /// Boot variant for a cached graph that no longer matches disk: publish it anyway —
    /// stale answers now beat "still indexing" for the minutes a full rebuild takes —
    /// and pre-claim the reload slot in the SAME lock hold, then let the normal reload
    /// lifecycle catch up (incrementally when eligible, else a full rebuild). The
    /// atomic Ready+Running publish keeps every existing guard honest:
    /// `freshness()`/`try_claim_reload` stay single-flight against the pre-claimed
    /// slot, and the publication carries no observation, so no mark is consumed against
    /// it — unlike a fingerprint-clean cached publish, THIS snapshot does not reflect the
    /// leftover marks' causes. A snapshot from a
    /// straddled build (`force_stale`) was never coherent and is not served. No
    /// `notify_published`: the publish hook must only run against a build that
    /// reflects current disk.
    pub(super) fn try_publish_stale_and_catch_up(
        &self,
        workspace_root: &Path,
    ) -> PublishAttemptOutcome {
        if self.is_superseded() {
            return PublishAttemptOutcome::Refused(LoadFailure::new(
                LoadFailureReason::Superseded,
                super::types::SUPERSEDED_GRAPH_ERROR,
            ));
        }
        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        // One look at the file answers the token, the topology and the size together.
        let Ok(inspected) = self.inspect_unpublished(|graph| {
            graph.freshness_token().map(|token| {
                (
                    token,
                    super::scan::graph_matches_live_project(graph, &project),
                    super::scan::graph_matches_platform_help(
                        graph,
                        self.platform_help_fingerprint(),
                    ),
                    graph.files(),
                )
            })
        }) else {
            return PublishAttemptOutcome::FallBack; // missing, truncated, or stale-schema → full rebuild
        };
        let Ok((
            (revision, fingerprint, force_stale),
            matches_live_project,
            matches_platform_help,
            files,
        )) = inspected
        else {
            return PublishAttemptOutcome::FallBack;
        };
        if force_stale {
            return PublishAttemptOutcome::FallBack;
        }
        if !matches_platform_help {
            tracing::info!(
                "cached graph database was built for another platform-help snapshot; rebuilding instead of serving it stale"
            );
            return PublishAttemptOutcome::FallBack;
        }
        // Stale on FILES is what this path exists to serve — stale on TOPOLOGY is not. A build
        // made under a different extension topology resolves names differently, so publishing it
        // would answer questions about a project shape this workspace no longer has, and every
        // later reader would compare against the foreign topology adopted here and find it
        // consistent. The clean-match path above rejects it implicitly (its fingerprint covers
        // the topology); here it has to be said.
        //
        // Not publishing it costs the transition WITNESS, though: the whole-collection context
        // re-render is normally requested by a publish that observes its predecessor's topology
        // differing from its own, and refusing to publish leaves nothing to differ from. The
        // difference is visible right here — cached file versus live configuration — so the
        // request is raised directly and the rebuild's publish carries it.
        if !matches_live_project {
            tracing::info!(
                "cached graph database was built for another extension topology; \
                 rebuilding instead of serving it stale, and re-rendering search contexts"
            );
            super::state::lock_recover(&self.debt).record_hook(super::debt::HookDebt {
                topology: true,
                roots: false,
                marks: false,
            });
            return PublishAttemptOutcome::FallBack;
        }
        let files = files.unwrap_or(0);
        let prepared = match self.prepare_snapshot_pool(revision, fingerprint, force_stale) {
            Ok(prepared) => prepared,
            Err(SnapshotPrepareError::Open(error)) => {
                tracing::warn!(
                    error = %error,
                    "stale cached graph snapshot could not be prepared; rebuilding"
                );
                return PublishAttemptOutcome::FallBack;
            }
            Err(error @ SnapshotPrepareError::Changed) => {
                let error = prepare_failure(error);
                return PublishAttemptOutcome::Refused(error);
            }
        };

        // A stale cache, adopted on purpose while the catch-up is already claimed. It read
        // nothing and walked nothing for this publication, so it retires no obligation — and
        // its own unread metadata is still what it declares.
        let recovery = self.recovery_proof_with_roots(
            revision,
            prepared.declared_unread(),
            crate::graph::snapshot::RecoveryCoverage::None,
            project.search_roots.as_ref(),
        );
        if let Err(error) = install_failure(self.install_prepared_snapshot(
            prepared,
            Published {
                generation: revision,
                fingerprint,
                stale: true,
                // Pre-claimed: the catch-up spawned below owns the one reload slot.
                reload: ReloadState::Running,
                force_stale: false,
                search_roots: None,
                observed_through: None,
            },
            GraphStatus::Ready { files },
            // A placeholder publication; the catch-up build it spawns carries whatever
            // obligation is outstanding.
            None,
            None,
            recovery,
        )) {
            return PublishAttemptOutcome::Refused(error);
        }
        tracing::info!(
            files,
            revision,
            "published stale cached graph database; catch-up reload starting"
        );
        // The catch-up owns the slot this publication pre-claimed, so it needs a mandate of
        // its own: without one the loader falls back to reading whatever the debts say when it
        // gets there, which is the live re-read the ticket exists to remove.
        self.issue_handover_ticket();
        self.spawn_reload();
        #[cfg(test)]
        if let Some(hook) = self.handover_hook.clone() {
            hook(self);
        }
        PublishAttemptOutcome::Published
    }

    /// A failed initial load surfaces as `Failed`; a failed reload keeps the
    /// previous snapshot but flags `reload="failed"` so the agent sees it. A
    /// later drift check retries the reload (the throttle bounds the retry rate).
    ///
    /// A transient refusal keeps its retry budget. An operation error stops that obligation,
    /// but fresh external work may start a new graph epoch; terminal lease outcomes never do.
    pub(super) fn record_load_failure(
        &self,
        is_reload: bool,
        failure: LoadFailure,
    ) -> bsl_search::lifecycle::Outcome {
        let outcome = failure.lifecycle_outcome();
        if let Some(context) = bsl_search::lifecycle::Context::current() {
            let result = match failure.reason {
                LoadFailureReason::TransientRefusal => "transient_refusal",
                LoadFailureReason::OperationError => "operation_error",
                LoadFailureReason::Superseded => "superseded",
                LoadFailureReason::Released => "released",
            };
            context.graph_event(
                bsl_search::lifecycle::GraphObservation::new(
                    "graph_reload",
                    if is_reload { "workspace_drift" } else { "initial_load" },
                    "outcome",
                    result,
                )
                .with_counts(None, None, None, None),
            );
        }
        let kind = match failure.reason {
            LoadFailureReason::TransientRefusal => super::debt::FailureKind::Transient,
            LoadFailureReason::OperationError => super::debt::FailureKind::Operation,
            LoadFailureReason::Superseded | LoadFailureReason::Released => {
                super::debt::FailureKind::Terminal
            }
        };
        // One debt for every way a build can end badly, and the schedule that paces its
        // retries belongs to it. The drift that arrived WHILE the build ran needs nothing
        // special: it is recorded against its own fact and is still owed, because no
        // publication observed it.
        let rearmed = self.record_admission_failure(kind, |inner| {
            inner.build_ticker = None;
            if is_reload {
                if let Some(p) = inner.published.as_mut() {
                    p.reload = ReloadState::Failed(failure.message);
                }
            } else {
                inner.status = GraphStatus::Failed(failure.message);
            }
        });
        self.settle_mark_obligation();
        // Started here only when a change delivered DURING this build opened a new epoch for
        // it: nothing else will deliver that change again. An ordinary failure waits for its
        // own schedule, and the watcher is what runs it — retrying on the failing thread would
        // spend the whole budget in a tight loop.
        if rearmed {
            self.drive();
        }
        outcome
    }
}

/// Build the graph into the canonical path with the full publication bracket:
/// fingerprint the workspace before and after (so a build that straddled a disk write
/// is marked `force_stale`), stamp that marker plus the file count into the file's own
/// meta, then atomically rename the temp file into place — a reader sees the previous
/// database until the swap, never a half-written one. Shared by the lazy loader
/// ([`GraphState::run_load`]) and the fused cold build; when `chunk_sink` is present,
/// the search index's chunks are streamed from the same parse pass. Returns
/// a [`PublishedBuild`].
fn build_and_publish_graph_file(
    workspace_root: &Path,
    generation: u64,
    graph: &GraphState,
    chunk_sink: Option<&mut dyn ide::FusedChunkSink>,
) -> Result<PublishedBuild, LoadFailure> {
    // Subscribe before the authoritative pre-scan: any edit after it belongs to the lowering
    // closure, even when an ABA sequence settles back to the same final fingerprint.
    let coherence = BuildCoherence::begin(graph);
    // ONE project snapshot and ONE scanned universe serve the pre-fingerprint,
    // the build and the persisted `files` rows: every pre-publication pass sees
    // the same tree by construction. Only the straddle check walks again.
    let project =
        crate::graph::ProjectSnapshot::load_excluding(workspace_root, &graph.cache_exclusions());
    let pre = crate::graph::universe::ScannedUniverse::scan_project(&project);
    build_and_publish_scanned_inner(
        workspace_root,
        &project,
        &pre,
        generation,
        graph,
        chunk_sink,
        coherence,
    )
}

/// The publication over an ALREADY-SCANNED universe — split from
/// [`build_and_publish_graph_file`] so a test can mutate the tree between the
/// pre-scan and the build and observe that the build does not see the mutation.
/// The build's temporary database, removed on every way out of the build.
///
/// Each build takes a name nobody else will reuse, so anything that leaves without publishing —
/// an operation error, or a panic unwinding out of the builder into the loader's `catch_unwind` —
/// leaves a database the size of the workspace behind for the life of the cache directory. The
/// published build is renamed out of this path, so removing it afterwards finds nothing.
#[cfg(test)]
struct TempBuildFile(std::path::PathBuf);

#[cfg(test)]
impl Drop for TempBuildFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
fn build_and_publish_scanned(
    workspace_root: &Path,
    project: &crate::graph::ProjectSnapshot,
    pre: &crate::graph::universe::ScannedUniverse,
    generation: u64,
    graph: &GraphState,
    chunk_sink: Option<&mut dyn ide::FusedChunkSink>,
) -> Result<PublishedBuild, LoadFailure> {
    build_and_publish_scanned_inner(
        workspace_root,
        project,
        pre,
        generation,
        graph,
        chunk_sink,
        BuildCoherence::begin(graph),
    )
}

struct BuildCoherence {
    cursor: Option<crate::change_hub::CursorLease>,
    cutoff: u64,
}

impl BuildCoherence {
    fn begin(graph: &GraphState) -> Self {
        Self {
            cursor: graph
                .change_hub
                .as_ref()
                .map(|hub| crate::change_hub::CursorLease::new(hub.clone())),
            cutoff: graph.observation(),
        }
    }
}

fn build_and_publish_scanned_inner(
    workspace_root: &Path,
    project: &crate::graph::ProjectSnapshot,
    pre: &crate::graph::universe::ScannedUniverse,
    generation: u64,
    graph: &GraphState,
    chunk_sink: Option<&mut dyn ide::FusedChunkSink>,
    coherence: BuildCoherence,
) -> Result<PublishedBuild, LoadFailure> {
    if !graph.validate_workspace_scope() {
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph candidate preparation",
        ));
    }
    let fp_pre = graph
        .fingerprint_of(&pre.stats, project)
        .ok_or_else(|| LoadFailure::operation("incomplete portable pre-scan fingerprint"))?;
    let out_path = graph.graph_db_path().expect("workspace graph has cache layout");
    // Asked before the minutes of building, and asked again at the rename: a database of a
    // newer format is neither built over nor replaced.
    let base = {
        let _use = graph
            .store
            .use_file()
            .map_err(|error| LoadFailure::new(LoadFailureReason::Superseded, error.to_string()))?;
        publication_base(&out_path)?
    };
    let cache = graph.cache().expect("workspace graph has cache layout");
    let candidate = cache.graph_candidate_path();
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).map_err(LoadFailure::operation)?;
    }
    let _candidate_lock = hold_candidate(graph, &cache.graph_candidate_lock_path())?;
    let resumed =
        resume_pending_full_candidate(workspace_root, graph, project, generation, base.as_deref())?;
    // A fused build streams the search chunks from its own parse pass, so only a build that
    // streams nothing may take a candidate prepared earlier instead of building.
    let reusable = match inspect_candidate(&candidate, base.as_deref(), fp_pre, pre.clean()) {
        CandidateState::Blocked(reason) => {
            tracing::error!(path = %candidate.display(), "{reason}");
            return Err(LoadFailure::new(LoadFailureReason::OperationError, reason));
        }
        CandidateState::Reusable { modules, revision } if chunk_sink.is_none() => {
            Some((modules, revision))
        }
        CandidateState::Reusable { .. } | CandidateState::Stale | CandidateState::Absent => None,
    };
    let (modules, force_stale, generation, published_fingerprint, observed_through) = match reusable
    {
        Some((modules, revision)) => {
            tracing::info!(
                path = %candidate.display(),
                "installing the replacement prepared earlier from the same publication and \
                 sources; not building it again"
            );
            let (fingerprint, frontier) = resumed
                .map_or((fp_pre, None), |(fingerprint, frontier)| (fingerprint, Some(frontier)));
            (modules, false, revision, fingerprint, frontier)
        }
        None => {
            let (modules, force_stale, fingerprint, frontier) = build_candidate(
                workspace_root,
                project,
                pre,
                generation,
                graph,
                chunk_sink,
                &candidate,
                base.as_deref(),
                fp_pre,
                coherence,
            )?;
            (modules, force_stale, generation, fingerprint, frontier)
        }
    };
    let mut delays =
        INSTALL_RETRY_DELAYS.iter().copied().chain(std::iter::repeat(INSTALL_RETRY_LAST));
    let pause = loop {
        match publish_or_discard(graph, &candidate, &out_path, base.as_deref(), true)? {
            Replaced::Done(pause) => break pause,
            Replaced::ReadersBusy => {
                let delay = delays.next().expect("the retry schedule never ends");
                tracing::info!(
                    retry_in_secs = delay.as_secs(),
                    "a graph read outlasted the installation wait; the published graph serves \
                     on, and the prepared replacement is installed again without rebuilding it"
                );
                if graph.stop.sleep(delay) || graph.lease_is_terminal() {
                    return Err(left_before_installation(
                        graph,
                        "the prepared graph replacement was not installed before this daemon left",
                    ));
                }
            }
        }
    };
    let _ = std::fs::remove_file(candidate_marker_path(&candidate));
    let prepared = open_installed_replacement(
        graph,
        generation,
        published_fingerprint,
        force_stale,
        &out_path,
        pause,
    )?;
    let summary = GraphBuildModules { modules };
    // Borrowed from the walk, not cloned out of it: what the coverage needs is membership, and
    // the universe already holds every address it listed.
    let enumerated: std::collections::HashSet<bsl_search::FileKey> = project
        .search_roots
        .as_ref()
        .map(|roots| pre.stats.iter().filter_map(|stat| stat.key(roots)).collect())
        .unwrap_or_default();
    let recovery = graph.recovery_proof_with_roots(
        generation,
        prepared.declared_unread(),
        crate::graph::snapshot::RecoveryCoverage::WalkedKeys {
            scope: crate::graph::snapshot::recovery_scope_of(project),
            enumerated: &enumerated,
            complete: pre.clean(),
            straddled: force_stale,
        },
        project.search_roots.as_ref(),
    );
    Ok(PublishedBuild {
        generation,
        files: summary.modules,
        xml_files: pre
            .stats
            .iter()
            .filter(|stat| {
                bsl_conventions::str_has_extension(&stat.path, bsl_conventions::XML_EXTENSION)
            })
            .count(),
        fingerprint: published_fingerprint,
        observed_through,
        force_stale,
        scan_roots: project.scan_roots.clone(),
        declaration_epoch: project.declaration_epoch,
        physical_topology: super::scan::topology_u64(&project.configs),
        search_roots: project.search_roots.clone(),
        prepared,
        recovery,
    })
}

/// Take the replacement for this build, waiting while another builder holds it. The access lock
/// does not cover it: a superseded owner lets the graph go once its reads return, while its
/// build may still be writing the replacement by path.
fn hold_candidate(
    graph: &GraphState,
    lock_path: &Path,
) -> Result<crate::workspace_lease::ExclusiveFileLock, LoadFailure> {
    hold_candidate_until(graph, lock_path, None)
}

fn hold_candidate_until(
    graph: &GraphState,
    lock_path: &Path,
    deadline: Option<std::time::Instant>,
) -> Result<crate::workspace_lease::ExclusiveFileLock, LoadFailure> {
    let mut warned = false;
    loop {
        if let Some(lock) = crate::workspace_lease::ExclusiveFileLock::try_acquire(lock_path)
            .map_err(LoadFailure::operation)?
        {
            return Ok(lock);
        }
        if !warned {
            warned = true;
            tracing::info!(
                path = %lock_path.display(),
                "another builder still holds the graph replacement; waiting for it to let go"
            );
        }
        if graph.lease_is_terminal() {
            return Err(left_before_installation(
                graph,
                "the graph replacement was still held by another builder when this daemon left",
            ));
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(LoadFailure::refused(
                "incremental graph candidate deadline expired while waiting for its writer lock",
            ));
        }
        let delay = deadline
            .map(|deadline| {
                CANDIDATE_RETRY.min(deadline.saturating_duration_since(std::time::Instant::now()))
            })
            .unwrap_or(CANDIDATE_RETRY);
        if graph.stop.sleep(delay) {
            return Err(left_before_installation(
                graph,
                "the graph replacement was still held by another builder when this daemon left",
            ));
        }
    }
}

/// Why a build gave up waiting: the workspace is lost for good, or the daemon is stopping.
fn left_before_installation(graph: &GraphState, stopping: &str) -> LoadFailure {
    if graph.lease_is_terminal() {
        lost_workspace_failure(graph)
    } else {
        LoadFailure::new(LoadFailureReason::TransientRefusal, stopping)
    }
}

/// How often a build waiting for the replacement another builder holds tries again.
const CANDIDATE_RETRY: std::time::Duration = std::time::Duration::from_millis(250);

/// The module count a full publication covers, whether it was built now or earlier.
struct GraphBuildModules {
    modules: usize,
}

/// How long an installation waits for the reads in flight before it lets the old graph serve on.
const INSTALL_READERS_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// When a replacement whose installation found readers is tried again, without being rebuilt.
const INSTALL_RETRY_DELAYS: [std::time::Duration; 4] = [
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(8),
];
const INSTALL_RETRY_LAST: std::time::Duration = std::time::Duration::from_secs(30);

/// Who a replacement next to the graph belongs to and what it was prepared from, written before
/// the replacement itself: a candidate without one is not this program's to overwrite.
#[derive(serde::Serialize, serde::Deserialize)]
struct CandidateMarker {
    format: u32,
    base: Option<String>,
    /// Set once the replacement is stamped, checked and synced; its rows alone look finished
    /// long before that.
    #[serde(default)]
    complete: bool,
}

/// Replaced by a rename, never rewritten in place: a marker torn by a crash would read as one of
/// unknown origin and block every later build.
fn write_candidate_marker(candidate: &Path, marker: &CandidateMarker) -> Result<(), LoadFailure> {
    let path = candidate_marker_path(candidate);
    let staged = path.with_extension("owner.tmp");
    std::fs::write(&staged, serde_json::to_string(marker).map_err(LoadFailure::operation)?)
        .map_err(LoadFailure::operation)?;
    std::fs::rename(&staged, &path).map_err(LoadFailure::operation)
}

fn candidate_marker_path(candidate: &Path) -> PathBuf {
    candidate.with_extension("db.owner")
}

fn remove_candidate_files(candidate: &Path) {
    for suffix in ["", "-wal", "-shm"] {
        let path = candidate.with_file_name(format!(
            "{}{suffix}",
            candidate.file_name().and_then(|name| name.to_str()).unwrap_or("bsl-graph.pending.db")
        ));
        let _ = std::fs::remove_file(path);
    }
    // Keep the owner marker if the database itself could not be removed, so the next check
    // does not misclassify our own leftover file as one of unknown origin.
    if !candidate.exists() {
        let _ = std::fs::remove_file(candidate_marker_path(candidate));
    }
}

/// What a replacement found next to the graph may be used for.
enum CandidateState {
    Absent,
    /// This program's own, complete, prepared from the publication and sources a build would
    /// start from now: installed instead of rebuilt.
    Reusable {
        modules: usize,
        revision: u64,
    },
    /// This program's own, but prepared from another publication, other sources or never
    /// finished: the next build writes over it.
    Stale,
    /// Not provably this program's, or of a format it does not write: nothing is built over it.
    Blocked(String),
}

fn inspect_candidate(
    candidate: &Path,
    base: Option<&str>,
    fp_now: crate::graph_db::GraphFp,
    clean_now: bool,
) -> CandidateState {
    if !candidate.exists() {
        return CandidateState::Absent;
    }
    // gate-exempt: graph cache candidate marker, not a configuration source
    let marker = std::fs::read_to_string(candidate_marker_path(candidate))
        .ok()
        .and_then(|text| serde_json::from_str::<CandidateMarker>(&text).ok());
    let Some(marker) = marker else {
        return CandidateState::Blocked(format!(
            "a graph replacement of unknown origin is at {}; it is neither used nor overwritten — \
             move it away to let the graph be built",
            candidate.display()
        ));
    };
    let newer = super::snapshot::on_disk_identity(candidate)
        .ok()
        .flatten()
        .and_then(|identity| identity.schema_version)
        .is_some_and(|version| version > crate::graph_db::SCHEMA_VERSION);
    if marker.format > crate::graph_db::SCHEMA_VERSION || newer {
        return CandidateState::Blocked(format!(
            "the graph replacement at {} was prepared by a newer program; it is neither used nor \
             overwritten",
            candidate.display()
        ));
    }
    // An equal fingerprint over a walk that could not read everything proves nothing.
    if marker.format != crate::graph_db::SCHEMA_VERSION
        || marker.base.as_deref() != base
        || !marker.complete
        || !clean_now
    {
        return CandidateState::Stale;
    }
    match GraphDb::open(candidate).and_then(|db| {
        let (revision, fingerprint, force_stale) = db.freshness_token()?;
        Ok((revision, fingerprint, force_stale, db.files()?))
    }) {
        Ok((revision, fingerprint, false, modules)) if fingerprint == fp_now => {
            CandidateState::Reusable { modules, revision }
        }
        _ => CandidateState::Stale,
    }
}

/// Build the replacement into `candidate`, stamp what the post-scan found, and make it
/// ready to install — checked, closed and on disk — before anything waits on it.
#[allow(
    clippy::too_many_arguments,
    reason = "the build's own inputs, handed through from the one caller that prepares them"
)]
fn build_candidate(
    workspace_root: &Path,
    project: &crate::graph::ProjectSnapshot,
    pre: &crate::graph::universe::ScannedUniverse,
    generation: u64,
    graph: &GraphState,
    chunk_sink: Option<&mut dyn ide::FusedChunkSink>,
    candidate: &Path,
    base: Option<&str>,
    fp_pre: crate::graph_db::GraphFp,
    coherence: BuildCoherence,
) -> Result<(usize, bool, crate::graph_db::GraphFp, Option<u64>), LoadFailure> {
    if !graph.validate_workspace_scope() {
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph candidate write",
        ));
    }
    let mut marker = CandidateMarker {
        format: crate::graph_db::SCHEMA_VERSION,
        base: base.map(str::to_owned),
        complete: false,
    };
    write_candidate_marker(candidate, &marker)?;
    let built_at = chrono::Utc::now().to_rfc3339();
    let meta = crate::graph_db::GraphMeta {
        revision: generation,
        fingerprint: fp_pre,
        files: 0,
        built_at,
        publication_id: graph.next_publication_id(),
    };
    // `BuildCoherence` subscribed before the authoritative pre-scan. Its cutoff remains separate
    // from the ticket frontier: edits delivered before the scan are represented by `pre`, and
    // the retained cursor captures edits during lowering even if the watcher drains its cursor.
    let mut pending = super::state::PendingCandidate {
        path: candidate.to_path_buf(),
        base: base.map(str::to_owned),
        topology: project.portable_topology,
        frontier: coherence.cutoff,
        dirty_paths: std::collections::HashSet::new(),
        cursor: coherence.cursor,
        resumable: true,
    };
    let coherence_cutoff = pending.frontier;
    #[cfg(test)]
    graph.full_builds_started.fetch_add(1, Ordering::SeqCst);
    tracing::info!(
        generation,
        graph_operation = "full_started",
        stage = "projection",
        "graph full projection started"
    );
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "full_build",
                "coherent_projection_required",
                "projection",
                "started",
            )
            .with_counts(None, None, None, Some(0))
            .with_category("full_projection"),
        );
    }
    let ticker = Arc::new(ide::GraphBuildTicker::default());
    graph.start_cold_build_ticker(Arc::clone(&ticker));
    let summary = match crate::graph_db::build_graph_database_inner(
        project,
        pre,
        candidate,
        GRAPH_BUILD_BATCH,
        &meta,
        chunk_sink,
        Some(ticker),
    ) {
        Ok(summary) => summary,
        Err(error) => {
            intern::trim_raw_cache();
            profile::purge_allocator();
            return Err(LoadFailure::operation(error));
        }
    };
    // The cold graph build transiently allocates several GiB across worker-pool arenas
    // (`GraphConfigCache`, batch salsa databases, `GraphIndex`, collected query refs).
    // All of those structures have been dropped by now; return their freed dirty/muzzy
    // pages to the OS immediately so subsequent MCP requests do not sit on top of them.
    intern::trim_raw_cache();
    profile::purge_allocator();
    if !graph.validate_workspace_scope() {
        let _ = std::fs::remove_file(candidate);
        let _ = std::fs::remove_file(candidate_marker_path(candidate));
        return Err(LoadFailure::operation(
            "workspace cache scope changed during graph candidate build",
        ));
    }
    #[cfg(test)]
    graph.enter_build_candidate_hook();
    // The post-scan derives a FRESH project snapshot AND a fresh walk: the straddle
    // check must see the world as it is now, or a topology/root change landing
    // mid-build would compare the frozen snapshot against itself and publish clean.
    let post_project =
        crate::graph::ProjectSnapshot::load_excluding(workspace_root, &graph.cache_exclusions());
    let post = crate::graph::universe::ScannedUniverse::scan_project(&post_project);
    let fp_post = graph
        .fingerprint_of(&post.stats, &post_project)
        .ok_or_else(|| LoadFailure::operation("incomplete portable post-scan fingerprint"))?;
    if !graph.validate_workspace_scope() {
        let _ = std::fs::remove_file(candidate);
        let _ = std::fs::remove_file(candidate_marker_path(candidate));
        return Err(LoadFailure::operation(
            "workspace cache scope changed during graph candidate build",
        ));
    }
    // A delivery after the analyzer started lowering may have landed and then been reverted
    // before the post-scan (the ABA case), leaving equal fingerprints that do not describe the
    // bytes the analyzer consumed. A delivery before this boundary is represented by `pre`.
    let hub_moved = graph.observation() > coherence_cutoff;
    let hub_unhealthy = graph.change_hub.as_ref().is_some_and(|hub| {
        !matches!(
            hub.health_for(lock_recover(&graph.hub_cursor).peek()),
            crate::change_hub::Health::Healthy
        )
    });
    // A short/unreadable walk is degraded coverage, not evidence that the analyzer consumed
    // bytes from two different workspace states. Keep the established force_stale publication
    // for that case so scoped answers and recovery probes can continue. Only a changed
    // fingerprint or a delivered fact inside the lowering window proves a straddle and requires
    // private catch-up before installation.
    let observed_straddle = build_candidate_observed_straddle(fp_pre, fp_post, hub_moved);
    let mut published_frontier = None;
    let (fp_publish, publish_clean) = if observed_straddle {
        let catchup = catch_up_straddled_candidate(
            workspace_root,
            graph,
            candidate,
            project,
            generation,
            base,
            &mut pending,
            std::time::Instant::now() + INCREMENTAL_CANDIDATE_BUDGET,
        );
        match catchup {
            Err(error) => {
                if error.reason == LoadFailureReason::TransientRefusal && pending.resumable {
                    *lock_recover(&graph.pending_candidate) = Some(pending);
                } else if !pending.resumable {
                    remove_candidate_files(candidate);
                }
                return Err(error);
            }
            Ok(Some((fingerprint, clean))) => {
                published_frontier = Some(pending.frontier);
                (fingerprint, clean)
            }
            Ok(None) => {
                if pending.resumable {
                    *lock_recover(&graph.pending_candidate) = Some(pending);
                    return Err(LoadFailure::refused(
                        "straddled graph candidate could not be proven coherent within its catch-up budget",
                    ));
                }
                remove_candidate_files(candidate);
                return Err(LoadFailure::refused(
                    "straddled graph candidate cannot finish incrementally; candidate discarded",
                ));
            }
        }
    } else {
        (fp_post, pre.clean() && post.clean() && !hub_unhealthy)
    };
    let force_stale = !publish_clean;
    {
        let conn = rusqlite::Connection::open(candidate).map_err(LoadFailure::operation)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', ?1)",
            rusqlite::params![if force_stale { "1" } else { "0" }],
        )
        .map_err(LoadFailure::operation)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('fingerprint', ?1)",
            rusqlite::params![fp_publish.files.to_string()],
        )
        .map_err(LoadFailure::operation)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('topology_fp', ?1)",
            rusqlite::params![fp_publish.topology.to_string()],
        )
        .map_err(LoadFailure::operation)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('platform_help_fp', ?1)",
            rusqlite::params![fp_publish.platform_help.to_string()],
        )
        .map_err(LoadFailure::operation)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('files', ?1)",
            rusqlite::params![summary.modules.to_string()],
        )
        .map_err(LoadFailure::operation)?;
    }
    // Checked, closed and synced here, before any read is held back for it.
    GraphDb::open(candidate).and_then(|db| db.quick_check()).map_err(|error| {
        LoadFailure::operation(format!("the built graph failed its check: {error}"))
    })?;
    // Opened for writing: Windows refuses to flush a read-only handle.
    let file =
        std::fs::OpenOptions::new().write(true).open(candidate).map_err(LoadFailure::operation)?;
    file.sync_all().map_err(LoadFailure::operation)?;
    marker.complete = true;
    write_candidate_marker(candidate, &marker)?;
    crate::graph_db::record_candidate(file.metadata().map_err(LoadFailure::operation)?.len());
    Ok((summary.modules, force_stale, fp_publish, published_frontier))
}

/// Open the replacement just renamed in and check it is the publication that was built. A
/// replacement already in place is not replaced again: an open that fails is retried, and one
/// that keeps failing leaves the graph unavailable rather than served from a guess.
fn open_installed_replacement(
    graph: &GraphState,
    generation: u64,
    fp_pre: crate::graph_db::GraphFp,
    force_stale: bool,
    out_path: &Path,
    pause: super::snapshot::ReplacementPause,
) -> Result<PreparedSnapshotPool, LoadFailure> {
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

/// Whether a finished build must be marked `force_stale` — never served as a
/// coherent snapshot. Two ways to lose the claim: the tree moved while the build
/// ran (the fingerprints differ), or either bracketing scan could not speak for
/// the whole tree (short coverage or degraded identity). The second term is what
/// a fingerprint comparison alone cannot see: an unreadable EMPTY subtree leaves
/// both fingerprints equal while hiding an unknown amount of tree.
fn publish_force_stale(
    fp_pre: crate::graph_db::GraphFp,
    fp_post: crate::graph_db::GraphFp,
    pre_clean: bool,
    post_clean: bool,
) -> bool {
    fp_pre != fp_post || !pre_clean || !post_clean
}

/// Whether there is positive evidence that lowering crossed a workspace change. Incomplete
/// visibility and a degraded hub still make a publication stale, but alone do not prove that
/// the rows mixed two versions of a file.
fn build_candidate_observed_straddle(
    fp_pre: crate::graph_db::GraphFp,
    fp_post: crate::graph_db::GraphFp,
    hub_moved: bool,
) -> bool {
    fp_pre != fp_post || hub_moved
}

/// Whether an on-disk build may be adopted as FRESH. `force_stale` means it never
/// was a coherent snapshot; a fingerprint mismatch means the workspace moved since
/// it was built; an unclean scan means `fp_now` describes only the part of the
/// tree the scan could see — equality against it proves nothing, so adoption is
/// refused even when the values match.
fn cache_is_reusable(
    force_stale: bool,
    stored: crate::graph_db::GraphFp,
    fp_now: crate::graph_db::GraphFp,
    scan_clean: bool,
) -> bool {
    !force_stale && scan_clean && stored == fp_now
}

/// Continue a full candidate that yielded its bounded catch-up. The candidate and retained hub
/// cursor are one process-local pending item; on restart the incomplete marker is discarded by
/// the existing candidate ownership rules.
fn resume_pending_full_candidate(
    workspace_root: &Path,
    graph: &GraphState,
    project: &crate::graph::ProjectSnapshot,
    generation: u64,
    base: Option<&str>,
) -> Result<Option<(crate::graph_db::GraphFp, u64)>, LoadFailure> {
    let mut pending = lock_recover(&graph.pending_candidate).take();
    let Some(mut pending) = pending.take() else { return Ok(None) };
    let started = std::time::Instant::now();
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "graph_candidate",
                "straddle_or_retry_budget",
                "resume",
                "started",
            )
            .with_category("private_candidate"),
        );
    }
    #[cfg(test)]
    {
        lock_recover(&graph.catchup_stats).1 += 1;
    }
    if !pending.resumable
        || pending.base.as_deref() != base
        || pending.path
            != graph.cache().expect("workspace graph has cache layout").graph_candidate_path()
        || pending.topology != project.portable_topology
    {
        return Ok(None);
    }
    // gate-exempt: graph cache candidate marker, not a configuration source
    let marker_text = match std::fs::read_to_string(candidate_marker_path(&pending.path)) {
        Ok(text) => text,
        Err(_) => return Ok(None),
    };
    let marker: CandidateMarker = match serde_json::from_str(&marker_text) {
        Ok(marker) => marker,
        Err(_) => return Ok(None),
    };
    if marker.format != crate::graph_db::SCHEMA_VERSION
        || marker.base.as_deref() != base
        || marker.complete
    {
        return Ok(None);
    }
    let pending_path = pending.path.clone();
    match catch_up_straddled_candidate(
        workspace_root,
        graph,
        &pending_path,
        project,
        generation,
        base,
        &mut pending,
        std::time::Instant::now() + INCREMENTAL_CANDIDATE_BUDGET,
    ) {
        Ok(Some((fingerprint, true))) => {
            let marker_path = candidate_marker_path(&pending.path);
            let marker_text =
                // gate-exempt: graph cache candidate marker, not a configuration source
                std::fs::read_to_string(&marker_path).map_err(LoadFailure::operation)?;
            let mut marker: CandidateMarker =
                serde_json::from_str(&marker_text).map_err(LoadFailure::operation)?;
            if marker.base.as_deref() != base || marker.format != crate::graph_db::SCHEMA_VERSION {
                return Err(LoadFailure::operation("pending graph candidate ownership changed"));
            }
            let conn = rusqlite::Connection::open(&pending.path).map_err(LoadFailure::operation)?;
            conn.execute_batch("BEGIN IMMEDIATE;").map_err(LoadFailure::operation)?;
            for (key, value) in [
                ("revision", generation.to_string()),
                ("fingerprint", fingerprint.files.to_string()),
                ("topology_fp", fingerprint.topology.to_string()),
                ("platform_help_fp", fingerprint.platform_help.to_string()),
                ("force_stale", "0".to_owned()),
                ("publication_id", graph.next_publication_id()),
            ] {
                conn.execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, ?2)",
                    rusqlite::params![key, value],
                )
                .map_err(LoadFailure::operation)?;
            }
            conn.execute_batch("COMMIT;").map_err(LoadFailure::operation)?;
            drop(conn);
            crate::graph_query::GraphDb::open(&pending.path)
                .and_then(|db| db.quick_check())
                .map_err(LoadFailure::operation)?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&pending.path)
                .and_then(|file| file.sync_all())
                .map_err(LoadFailure::operation)?;
            marker.complete = true;
            write_candidate_marker(&pending.path, &marker)?;
            if let Some(context) = bsl_search::lifecycle::Context::current() {
                context.graph_event(
                    bsl_search::lifecycle::GraphObservation::new(
                        "graph_candidate",
                        "straddle_or_retry_budget",
                        "resume",
                        "complete",
                    )
                    .with_counts(
                        None,
                        None,
                        Some(INCREMENTAL_CANDIDATE_BUDGET.as_millis() as u64),
                        Some(started.elapsed().as_millis() as u64),
                    )
                    .with_category("private_candidate"),
                );
            }
            Ok(Some((fingerprint, pending.frontier)))
        }
        Ok(Some((_, false))) => {
            if pending.resumable {
                *lock_recover(&graph.pending_candidate) = Some(pending);
                emit_pending_resume_result(started, "candidate_pending");
                Err(LoadFailure::refused("pending graph candidate did not prove a complete scan"))
            } else {
                emit_pending_resume_result(started, "discarded");
                Ok(None)
            }
        }
        Ok(None) => {
            if pending.resumable {
                *lock_recover(&graph.pending_candidate) = Some(pending);
                emit_pending_resume_result(started, "candidate_pending");
                Err(LoadFailure::refused("pending graph candidate catch-up remains incomplete"))
            } else {
                emit_pending_resume_result(started, "discarded");
                Ok(None)
            }
        }
        Err(error) => {
            if error.reason == LoadFailureReason::TransientRefusal && pending.resumable {
                *lock_recover(&graph.pending_candidate) = Some(pending);
            }
            emit_pending_resume_result(
                started,
                if error.reason == LoadFailureReason::TransientRefusal {
                    "candidate_pending"
                } else {
                    "failed"
                },
            );
            Err(error)
        }
    }
}

fn emit_pending_resume_result(started: std::time::Instant, result: &'static str) {
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "graph_candidate",
                "straddle_or_retry_budget",
                "resume",
                result,
            )
            .with_counts(
                None,
                None,
                Some(INCREMENTAL_CANDIDATE_BUDGET.as_millis() as u64),
                Some(started.elapsed().as_millis() as u64),
            )
            .with_category("private_candidate"),
        );
    }
}

/// What identifies one attempt to patch: the publication it is written over, the fingerprint it
/// leads to and the files it rewrites. An attempt of the same plan that outlasts its SQL budget
/// twice is not tried a third time.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct PatchPlan {
    base: Option<String>,
    target: crate::graph_db::GraphFp,
    changed: Vec<PathBuf>,
}

struct PatchApplication {
    modules: usize,
    reprojected: usize,
    generation: u64,
    fingerprint: crate::graph_db::GraphFp,
    force_stale: bool,
    /// A private candidate proves the hub only through this retained cursor frontier.
    observed_through: Option<u64>,
    pause: super::snapshot::ReplacementPause,
}

impl GraphState {
    /// Count one overrun of `plan`'s budget; the count is of this process only and starts again
    /// when the plan changes.
    fn note_patch_overrun(&self, plan: &PatchPlan) -> u32 {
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

    fn patch_was_overrun(&self, plan: &PatchPlan) -> bool {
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
    pause: &super::snapshot::ReplacementPause,
) {
    match super::snapshot::on_disk_identity(db_path) {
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

const INCREMENTAL_CANDIDATE_BUDGET: std::time::Duration = std::time::Duration::from_secs(60);

fn record_retry_busy(
    reason: &'static str,
    stage: &'static str,
    dirty: Option<u64>,
    closure: Option<u64>,
    budget: Option<std::time::Duration>,
) {
    if let Some(context) = bsl_search::lifecycle::Context::current() {
        context.graph_event(
            bsl_search::lifecycle::GraphObservation::new(
                "incremental_reload",
                reason,
                stage,
                "retry_busy",
            )
            .with_counts(dirty, closure, budget.map(|value| value.as_millis() as u64), None)
            .with_category("busy"),
        );
    }
}

/// Finish a full projection that straddled ordinary body edits without publishing its mixed
/// input. The initial full projection has its own lifecycle and deadline; this bounded window
/// starts only after it completes. Existing graph/debt ownership remains the single scheduler.
#[allow(clippy::too_many_arguments, reason = "the candidate, its base and the build deadline")]
fn catch_up_straddled_candidate(
    workspace_root: &Path,
    graph: &GraphState,
    candidate: &Path,
    initial_project: &crate::graph::ProjectSnapshot,
    generation: u64,
    base: Option<&str>,
    pending: &mut super::state::PendingCandidate,
    deadline: std::time::Instant,
) -> Result<Option<(crate::graph_db::GraphFp, bool)>, LoadFailure> {
    let started = std::time::Instant::now();
    let roots = initial_project.search_roots.as_ref();
    let Some(roots) = roots else {
        pending.resumable = false;
        return Ok(None);
    };
    let Some(hub) = graph.change_hub.as_ref() else {
        pending.resumable = false;
        return Ok(None);
    };
    if pending.cursor.is_none() {
        pending.resumable = false;
        return Ok(None);
    }
    if pending.base.as_deref() != base || pending.path != candidate {
        pending.resumable = false;
        return Ok(None);
    }
    let Some(cursor) = pending.cursor.as_ref().and_then(crate::change_hub::CursorLease::cursor)
    else {
        return Ok(None);
    };
    let original_topology = initial_project.portable_topology;
    let mut latest_frontier = pending.frontier;
    let mut committed_steps = 0usize;

    for pass in 0..2 {
        if graph.lease_is_terminal() {
            return Err(lost_workspace_failure(graph));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        #[cfg(test)]
        {
            lock_recover(&graph.catchup_stats).0 += 1;
        }
        if !graph.validate_workspace_scope() {
            return Err(LoadFailure::operation(
                "workspace cache scope changed during graph catch-up",
            ));
        }
        let batch = hub.materialize(cursor);
        if batch.rescan_required
            || !matches!(hub.health_for(Some(cursor)), crate::change_hub::Health::Healthy)
        {
            pending.resumable = false;
            hub.acknowledge(&batch);
            return Ok(None);
        }
        let mut dirty_keys: std::collections::HashSet<bsl_search::FileKey> =
            batch.entries.iter().filter_map(|entry| roots.key_of_path(&entry.canonical)).collect();
        latest_frontier = batch.fact_seq().max(latest_frontier);
        pending.frontier = latest_frontier;
        #[cfg(test)]
        {
            let mut stats = lock_recover(&graph.catchup_stats);
            stats.2 = stats.2.max(latest_frontier);
        }
        pending.dirty_paths.extend(batch.entries.iter().map(|entry| entry.canonical.clone()));
        if pending.dirty_paths.len() > 8192 {
            pending.resumable = false;
            hub.acknowledge(&batch);
            return Ok(None);
        }
        dirty_keys.extend(pending.dirty_paths.iter().filter_map(|path| roots.key_of_path(path)));
        hub.acknowledge(&batch);

        let project = crate::graph::ProjectSnapshot::load_excluding(
            workspace_root,
            &graph.cache_exclusions(),
        );
        if !project.validated || project.portable_topology != original_topology {
            pending.resumable = false;
            return Ok(None);
        }
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        if !universe.clean() {
            // A file that stays unreadable would refuse every resume, while a full build
            // publishes over it and marks the graph `force_stale`.
            pending.resumable = false;
            return Ok(None);
        }
        if std::time::Instant::now() >= deadline {
            if committed_steps == 0 {
                pending.resumable = false;
            }
            return Ok(None);
        }
        let Some(fingerprint) = graph.fingerprint_of(&universe.stats, &project) else {
            return Ok(None);
        };
        let db = match GraphDb::open(candidate) {
            Ok(db) => db,
            Err(error) => return Err(LoadFailure::operation(error)),
        };
        let (_, candidate_fp, force_stale) =
            db.freshness_token().map_err(LoadFailure::operation)?;
        if !project.semantic_dependency_roots().is_empty() && candidate_fp != fingerprint {
            pending.resumable = false;
            return Ok(None);
        }
        if force_stale || candidate_fp.topology != original_topology {
            pending.resumable = false;
            return Ok(None);
        }
        let Some(diff) = super::scan::classify_changes_with_roots(
            &db.stored_fingerprints(),
            &universe.stats,
            project.search_roots.as_ref(),
        )
        .filter(|diff| diff.added.is_empty() && diff.removed.is_empty()) else {
            pending.resumable = false;
            return Ok(None);
        };
        let mut paths: std::collections::HashSet<PathBuf> =
            diff.modified.iter().map(PathBuf::from).collect();
        let by_key: std::collections::HashMap<_, _> = universe
            .stats
            .iter()
            .filter_map(|stat| stat.key(roots).map(|key| (key, PathBuf::from(&stat.path))))
            .collect();
        paths.extend(dirty_keys.iter().filter_map(|key| by_key.get(key).cloned()));
        if paths.iter().any(|path| !universe.files.iter().any(|(_, found)| found == path)) {
            pending.resumable = false;
            return Ok(None);
        }
        if paths.is_empty() {
            // A path delivered after the final batch but before this check belongs to the next
            // pass; never advance the proven frontier by merely sampling the global sequence.
            if graph.observation() > latest_frontier {
                if pass == 0 {
                    continue;
                }
                return Ok(None);
            }
            pending.dirty_paths.clear();
            pending.frontier = latest_frontier;
            if let Some(context) = bsl_search::lifecycle::Context::current() {
                context.graph_event(
                    bsl_search::lifecycle::GraphObservation::new(
                        "graph_candidate",
                        "straddle_or_retry_budget",
                        "catchup",
                        "coherent",
                    )
                    .with_counts(
                        Some(0),
                        Some(0),
                        Some(
                            deadline
                                .saturating_duration_since(std::time::Instant::now())
                                .as_millis() as u64,
                        ),
                        Some(started.elapsed().as_millis() as u64),
                    )
                    .with_category("private_candidate"),
                );
            }
            return Ok(Some((fingerprint, true)));
        }
        let dirty_count = paths.len() as u64;
        let stored_sig = db.stored_sig_hashes();
        let mut changed = Vec::new();
        let mut metadata_paths = Vec::new();
        let mut xml_observations = Vec::new();
        for path in paths {
            if bsl_conventions::str_has_extension(
                &path.to_string_lossy(),
                bsl_conventions::XML_EXTENSION,
            ) {
                let Some(key) = universe.key_for_path(roots, &path) else {
                    pending.resumable = false;
                    return Ok(None);
                };
                let current_sig = super::scan::xml_semantic_hash_file(&path).map(|hash| {
                    u64::from_le_bytes(hash[..8].try_into().expect("BLAKE3 hash has 8 bytes"))
                });
                xml_observations.push((path.clone(), current_sig));
                if current_sig.is_none() || current_sig != stored_sig.get(&key).copied().flatten() {
                    metadata_paths.push(path);
                }
            } else if project_model::is_metadata_path(&path) {
                metadata_paths.push(path);
            } else if project_model::is_bsl_source_path(&path) {
                changed.push(path);
            }
        }
        changed.sort();
        metadata_paths.sort();
        let (owner_ids, form_paths) = if metadata_paths.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let Some(delta) = crate::graph_db::local_metadata_delta(
                &project,
                &universe,
                candidate,
                &metadata_paths,
            )
            .map_err(LoadFailure::operation)?
            else {
                pending.resumable = false;
                return Ok(None);
            };
            delta
        };
        let profiles = crate::graph_db::recompute_module_profiles_aliased(
            &project,
            &universe.files,
            &changed,
            &universe.walked_aliases(),
        )
        .map_err(LoadFailure::operation)?;
        if std::time::Instant::now() >= deadline {
            if committed_steps == 0 {
                pending.resumable = false;
            }
            return Ok(None);
        }
        let mut sig_changed = Vec::new();
        for path in &changed {
            let key_text = path.to_string_lossy().into_owned();
            let Some(profile) = profiles.get(&key_text) else { return Ok(None) };
            let Some(key) =
                project.search_roots.as_ref().and_then(|roots| universe.key_for_path(roots, path))
            else {
                return Ok(None);
            };
            if !matches!(stored_sig.get(&key), Some(Some(hash)) if *hash == profile.sig_hash) {
                sig_changed.push((key_text, profile));
            }
        }
        let mut reprojection = changed.clone();
        reprojection.extend(form_paths.iter().cloned());
        if !sig_changed.is_empty() {
            let refs: Vec<(&str, &crate::graph_db::ModuleProfile)> =
                sig_changed.iter().map(|(path, profile)| (path.as_str(), *profile)).collect();
            let Some(callers) = db
                .caller_delta_plan(&refs, project.search_roots.as_ref())
                .map_err(LoadFailure::operation)?
            else {
                // Only a full build finds these callers. Resuming would plan the same delta
                // and decline it again, and the graph would never publish.
                pending.resumable = false;
                return Ok(None);
            };
            reprojection.extend(callers);
            reprojection.sort();
            reprojection.dedup();
        }
        if let Some(context) = bsl_search::lifecycle::Context::current() {
            context.graph_event(
                bsl_search::lifecycle::GraphObservation::new(
                    "graph_candidate",
                    "straddle_or_retry_budget",
                    "catchup",
                    "apply_delta",
                )
                .with_counts(
                    Some(dirty_count),
                    Some(reprojection.len() as u64),
                    Some(deadline.saturating_duration_since(std::time::Instant::now()).as_millis()
                        as u64),
                    Some(started.elapsed().as_millis() as u64),
                )
                .with_category("private_candidate"),
            );
        }
        drop(db);
        let patch = match crate::graph_db::compute_body_patch_with_metadata(
            &project,
            &universe,
            candidate,
            &reprojection,
            &metadata_paths,
            &owner_ids,
            &form_paths,
            &xml_observations,
            Some(&profiles),
            GRAPH_BUILD_BATCH,
        ) {
            Ok(patch) => patch,
            Err(err) if crate::graph_db::incremental_fallback_reason(&err).is_some() => {
                pending.resumable = false;
                return Ok(None);
            }
            Err(err) => return Err(LoadFailure::operation(err)),
        };
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            if committed_steps == 0 {
                // Exhausted the whole catch-up budget without committing any step; retrying
                // the same bounded pass from scratch would fail identically. Drop resumable
                // so the next reload falls through to the unbounded build/patch path.
                pending.resumable = false;
            }
            return Ok(None);
        }
        let meta = crate::graph_db::GraphMeta {
            revision: generation,
            fingerprint,
            files: 0,
            built_at: chrono::Utc::now().to_rfc3339(),
            publication_id: graph.next_publication_id(),
        };
        #[cfg(test)]
        let patch_result = if graph.inject_patch_budget_once.swap(false, Ordering::SeqCst) {
            Err(crate::graph_db::PatchError::Budget)
        } else {
            crate::graph_db::begin_body_patch(
                candidate, &project, &universe, &patch, &meta, false, remaining,
            )
        };
        #[cfg(not(test))]
        let patch_result = crate::graph_db::begin_body_patch(
            candidate, &project, &universe, &patch, &meta, false, remaining,
        );
        let transaction = patch_result.map_err(|error| match error {
            crate::graph_db::PatchError::Busy => {
                record_retry_busy(
                    "catchup_sql_lock",
                    "catchup_sql",
                    Some(dirty_count),
                    Some(reprojection.len() as u64),
                    Some(remaining),
                );
                LoadFailure::refused("private graph catch-up candidate is busy")
            }
            crate::graph_db::PatchError::Budget => {
                if committed_steps == 0 {
                    pending.resumable = false;
                }
                LoadFailure::refused("graph catch-up reached its 60-second deadline")
            }
            crate::graph_db::PatchError::Failed(error) => LoadFailure::operation(error),
        })?;
        transaction.commit().map_err(LoadFailure::operation)?;
        committed_steps += 1;
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        pending.dirty_paths.clear();
        pending.frontier = latest_frontier;
        #[cfg(test)]
        if graph.catchup_yield_once.swap(false, Ordering::SeqCst) {
            return Ok(None);
        }
        if pass == 1 {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Apply one supported patch to an online backup, then use the existing candidate installer.
/// Copying and SQL hold neither the published-read pause nor the workspace lease.
#[allow(clippy::too_many_arguments, reason = "handed through from the one caller")]
fn apply_patch_candidate(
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
fn apply_patch_candidate_inner(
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
        super::snapshot::recover_hot_journal(db_path).map_err(LoadFailure::operation)?;
        let source_identity =
            super::snapshot::on_disk_identity(db_path).map_err(LoadFailure::operation)?;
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
            super::snapshot::on_disk_identity(&candidate).map_err(LoadFailure::operation)?;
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
        transaction.commit().map_err(LoadFailure::operation)?;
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
            let mut pending = super::state::PendingCandidate {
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
fn write_patch_in_place(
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
    pause: super::snapshot::ReplacementPause,
    coherence: &mut Option<BuildCoherence>,
) -> Result<PatchApplication, LoadFailure> {
    if !graph.validate_workspace_scope() {
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph patch preparation",
        ));
    }
    let base = plan.base.as_deref();
    let file_use = graph.store.use_file().map_err(|_| lost_workspace_failure(graph))?;
    super::snapshot::recover_hot_journal(db_path).map_err(LoadFailure::operation)?;
    let current = super::snapshot::on_disk_identity(db_path)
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
        drop(transaction);
        settle_after_rollback(graph, db_path, base, &pause);
        return Err(LoadFailure::new(
            LoadFailureReason::TransientRefusal,
            "workspace changed before graph patch commit; the published graph was preserved",
        ));
    }
    if !graph.validate_workspace_scope() {
        drop(transaction);
        settle_after_rollback(graph, db_path, base, &pause);
        return Err(LoadFailure::operation(
            "workspace cache scope changed before graph patch publication",
        ));
    }
    let mut held = Some(transaction);
    let outcome = graph.lease.publish_short(&mut held, |held| {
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
            let after = super::snapshot::recover_hot_journal(db_path)
                .and_then(|()| super::snapshot::on_disk_identity(db_path).map_err(Into::into));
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

/// What an attempt to rename a finished build over the shared database came to.
enum Replaced {
    /// The file is in place. Reads stay held until its pool is installed.
    Done(super::snapshot::ReplacementPause),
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
fn publish_or_discard(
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
        super::snapshot::Pausing::Paused(pause) => pause,
        super::snapshot::Pausing::ReadersBusy => return Ok(Replaced::ReadersBusy),
        super::snapshot::Pausing::Retired => {
            discard();
            return Err(lost_workspace_failure(graph));
        }
    };
    let replacement = super::snapshot::on_disk_identity(tmp_path)
        .ok()
        .flatten()
        .and_then(|identity| identity.publication_id);
    let outcome = graph.lease.publish_short(&mut (), |_| {
        // What an interrupted writer left is finished first — never carried over to the new
        // file or deleted by hand — so the identity read next is the file's settled one.
        super::snapshot::recover_hot_journal(out_path)
            .map_err(|error| PublishRefusal::Io(std::io::Error::other(error)))?;
        // Re-read under the fence: the database this build replaces must still be the one it
        // was prepared from, and a newer format is not replaced at all.
        let current = super::snapshot::on_disk_identity(out_path).map_err(PublishRefusal::Io)?;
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
            let in_place = super::snapshot::on_disk_identity(out_path)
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

/// The refusal of a publication by a process whose workspace was taken over or handed back.
fn lost_workspace_failure(graph: &GraphState) -> LoadFailure {
    if graph.lease.is_released() {
        LoadFailure::new(
            LoadFailureReason::Released,
            "workspace cache ownership was released before the graph build could be published",
        )
    } else {
        LoadFailure::new(
            LoadFailureReason::Superseded,
            "workspace cache ownership was superseded before the graph build could be published",
        )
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
fn publication_base(out_path: &Path) -> Result<Option<String>, LoadFailure> {
    let identity = super::snapshot::on_disk_identity(out_path).map_err(LoadFailure::operation)?;
    if let Some(version) = newer_format(identity.as_ref()) {
        return Err(newer_format_failure(out_path, version));
    }
    Ok(identity.and_then(|identity| identity.publication_id))
}

/// The format of a database newer than this program writes, when it is one.
fn newer_format(identity: Option<&super::snapshot::OnDiskIdentity>) -> Option<u32> {
    identity
        .and_then(|identity| identity.schema_version)
        .filter(|version| *version > crate::graph_db::SCHEMA_VERSION)
}

fn newer_format_failure(out_path: &Path, version: u32) -> LoadFailure {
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

/// The outcome of one full build+publish pass: what was published, the identity it
/// was published under, and the scan roots of the snapshot that built it (for the
/// post-publish hub re-arm).
struct PublishedBuild {
    /// The revision the publication carries: the one this build was given, or that of a
    /// replacement prepared earlier and installed as it was built.
    generation: u64,
    files: usize,
    xml_files: usize,
    fingerprint: crate::graph_db::GraphFp,
    /// A catch-up candidate proves hub events through this retained cursor frontier.
    observed_through: Option<u64>,
    force_stale: bool,
    scan_roots: Vec<PathBuf>,
    /// The age of the build snapshot these roots were taken from, for the hub declaration:
    /// the build and its declaration are separated by an arbitrary delay, during which a
    /// newer build may declare first (github#184).
    declaration_epoch: u64,
    physical_topology: u64,
    search_roots: Option<bsl_search::WorkspaceRoots>,
    prepared: PreparedSnapshotPool,
    /// What this build proved about the recovery obligations outstanding when it was
    /// prepared — assembled here, where the universe it walked is still in hand.
    recovery: crate::graph::debt::RecoveryPublicationProof,
}

/// Translates the graph pass's [`ide::ChunkRow`] stream into the search store for the
/// fused cold build. Filters to files under the search source root, writes each file's
/// chunks + FTS + graph context with NO embedding (filled later by
/// [`SearchEngine::embed_pending_chunks_standalone`]), and records the blake3 of the file's bytes
/// as the skip hash — matching the standalone indexer so a later run reuses unchanged
/// files.
struct FusedChunkWriter<'e> {
    engine: &'e mut SearchEngine,
    lease: crate::workspace_lease::WorkspaceLease,
    /// The engine's root table, cloned so writing through `engine` stays possible while
    /// attributing paths. Every registered root is indexed, and a file's key is decided by the
    /// same longest-prefix attribution the rest of the index uses.
    roots: Option<bsl_search::WorkspaceRoots>,
    /// Both spellings are needed when no root table is configured: the scan can emit
    /// the walked path while Windows canonicalization adds a verbatim-path prefix.
    source_root: PathBuf,
    canonical_source_root: Option<PathBuf>,
    failure: Option<LoadFailure>,
    /// A source pause skipped at least one module; the caller must discard this
    /// build's publication and rebuild after the pause lifts.
    paused: bool,
    observation: Option<bsl_search::lifecycle::Batch>,
}

impl<'e> FusedChunkWriter<'e> {
    fn new(
        engine: &'e mut SearchEngine,
        source_path: PathBuf,
        lease: crate::workspace_lease::WorkspaceLease,
    ) -> Self {
        let roots = engine.workspace_roots().cloned();
        let canonical_source_root = source_path.canonicalize().ok();
        let observation = Some(bsl_search::lifecycle::Batch::new(
            engine.store().db_path(),
            bsl_search::lifecycle::Reason::ExplicitRebuild,
        ));
        Self {
            engine,
            lease,
            roots,
            source_root: source_path,
            canonical_source_root,
            failure: None,
            paused: false,
            observation,
        }
    }

    fn finish(&mut self, outcome: bsl_search::lifecycle::Outcome) {
        if let Some(observation) = self.observation.take() {
            observation.finish(outcome);
        }
    }

    /// The store key of one emitted module, or `None` when it belongs to no registered root.
    fn key_of(&self, disk_path: &Path) -> Option<bsl_search::FileKey> {
        let Some(roots) = self.roots.as_ref() else {
            let rel = if let Ok(rel) = disk_path.strip_prefix(&self.source_root) {
                rel.to_path_buf()
            } else {
                // A file that can no longer be canonicalized still has a key: the rows carry
                // its canonical spelling already, and the read that follows reports it.
                let canonical_root = self.canonical_source_root.as_ref()?;
                let canonical =
                    disk_path.canonicalize().unwrap_or_else(|_| disk_path.to_path_buf());
                canonical.strip_prefix(canonical_root).ok()?.to_path_buf()
            };
            let rel = rel.to_string_lossy().replace('\\', "/");
            return (!rel.is_empty()).then(|| bsl_search::FileKey::configuration(rel));
        };
        roots.key_of_path(disk_path)
    }
}

impl ide::FusedChunkSink for FusedChunkWriter<'_> {
    fn emit_chunks(
        &mut self,
        rows: &[ide::ChunkRow],
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let context = self.observation.as_ref().expect("fused writer not finished").context();
        context.in_scope(|| {
            // The producer emits a module's chunks consecutively, so group consecutive
            // same-path rows into one per-file write (each module appears once per batch).
            let mut groups: Vec<(String, Vec<bsl_search::Chunk>, Vec<Option<String>>)> = Vec::new();
            for row in rows {
                if groups.last().map(|(p, _, _)| p.as_str()) != Some(row.path.as_str()) {
                    groups.push((row.path.clone(), Vec::new(), Vec::new()));
                }
                let (_, chunks, ctxs) = groups.last_mut().expect("just pushed");
                chunks.push(bsl_search::Chunk {
                    kind: row.kind,
                    name: row.symbol.clone(),
                    is_export: row.is_export,
                    annotations: row.annotations.clone(),
                    line_start: row.line_start,
                    line_end: row.line_end,
                    text: row.text.clone(),
                });
                ctxs.push(row.graph_context.clone());
            }

            for (abs, chunks, ctxs) in &mut groups {
                // Graph paths use `/` even on Windows. A canonical Windows path can start
                // with `\\?\`; turning that prefix into `//?/` makes it unreadable there.
                #[cfg(windows)]
                let disk_path = std::path::PathBuf::from(abs.replace('/', "\\"));
                #[cfg(not(windows))]
                let disk_path = std::path::PathBuf::from(abs.as_str());
                // A module outside every registered root is not this index's business. With a table
                // configured that means "under no declared root"; without one it means "outside the
                // configuration", which is the prefix check this used to be — a separator boundary
                // included, so `…/cf_ext` is never mistaken for a file inside `…/cf`.
                let Some(key) = self.key_of(&disk_path) else {
                    continue;
                };
                // Fused IDE rows also contain contexts for path-fallback methods, but the
                // published MCP provider enriches only metadata-shaped module paths. Keep
                // this persisted embedding context on that same store-key policy.
                if chunks
                    .iter()
                    .all(|chunk| ide::method_id_for_path(&key.path, &chunk.name).is_none())
                {
                    ctxs.fill(None);
                }
                // Check the pause against both the canonical path and the declared root
                // spelling (the row is canonical for a symlinked configuration root), and
                // mark the build for a fresh attempt rather than publishing a partial index.
                let walked_path = self
                    .roots
                    .as_ref()
                    .and_then(|roots| roots.resolve_walked(&key))
                    .unwrap_or_else(|| disk_path.clone());
                let bytes =
                    match stdx::read_gate::read_unless_paused_aliased(&disk_path, &walked_path) {
                        Ok(Some(b)) => b,
                        Ok(None) => {
                            self.paused = true;
                            continue;
                        }
                        Err(_) => {
                            bsl_search::lifecycle::decision(
                                self.engine.store().db_path(),
                                &key,
                                bsl_search::lifecycle::Reason::ReadError,
                                None,
                                None,
                            );
                            continue; // unreadable now → leave for the standalone indexer
                        }
                    };
                // The fused writer is one of the index-write paths, so the spelling it reached
                // this module through is recorded beside the key: a removal arriving as that
                // path finds it even when re-attribution cannot (github#192). Best effort —
                // losing the pair costs the fallback, not the build.
                if let Err(error) = self.engine.record_workspace_path_spelling(&disk_path, &key) {
                    tracing::warn!(
                        path = ?disk_path,
                        "failed to record the fused writer's path spelling: {error}"
                    );
                }
                let hash = bsl_search::content_blake3(&bytes);
                // Skip a file whose content is byte-identical to what is already stored: its
                // chunks and (paid-for) embeddings are kept. Re-ingesting would DELETE+reinsert
                // them with a NULL embedding and force a needless re-embed of the whole corpus on
                // every graph rebuild — the exact cost this avoids. The graph itself still rebuilds
                // fully (its own concern); only the embeddings stay incremental.
                //
                // Trade-off: the stored graph context records a method's *outbound* edges (whom it
                // calls / which metadata it reads). If a CALLEE is renamed or removed, an unchanged
                // caller's stored context can name the old target until that caller is itself
                // touched (or a `force_stale` rebuild re-ingests it). We accept this small
                // cross-file staleness in the embedding's context rather than re-embed every caller
                // of any changed symbol — embeddings are an approximation and this self-heals on the
                // next edit of the affected file.
                let stored = self.engine.store().file_hash(&key.root_id, &key.path);
                let reason = bsl_search::lifecycle::hash_reason(
                    stored.as_ref().map(|value| value.as_deref()).map_err(|_| ()),
                    &hash,
                );
                bsl_search::lifecycle::decision(
                    self.engine.store().db_path(),
                    &key,
                    reason,
                    stored.as_ref().ok().and_then(|value| value.as_deref()),
                    Some(&hash),
                );
                if reason == bsl_search::lifecycle::Reason::Unchanged {
                    continue;
                }
                match bsl_search::lifecycle::with_reason(reason, || {
                    self.lease.publish_checkpointed(|checkpoint| {
                        self.engine
                            .ingest_fused_file_checkpointed(&key, &hash, chunks, ctxs, checkpoint)
                    })
                }) {
                    LeaseOperationOutcome::Applied(()) => {}
                    LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
                        error,
                    )) => {
                        self.failure = Some(LoadFailure::operation(&error));
                        return Err(error.into());
                    }
                    LeaseOperationOutcome::OperationError(LeaseOperationError::Lease(error)) => {
                        self.failure = Some(LoadFailure::operation(error));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::TransientRefusal => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::TransientRefusal,
                            "workspace cache ownership was temporarily refused during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::Superseded => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::Superseded,
                            "workspace cache ownership was superseded during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                    LeaseOperationOutcome::Released => {
                        self.failure = Some(LoadFailure::new(
                            LoadFailureReason::Released,
                            "workspace cache ownership was released during fused ingest",
                        ));
                        return Err(std::io::Error::other("fused ingest stopped").into());
                    }
                }
                #[cfg(test)]
                FUSED_FILE_COMMITTED_HOOK.with(|hook| {
                    if let Some(hook) = hook.borrow_mut().take() {
                        hook();
                    }
                });
            }
            Ok(())
        })
    }
}

#[cfg(test)]
fn bsl_module_total_filekeys(
    stored_fp: &std::collections::HashMap<bsl_search::FileKey, [u8; 32]>,
) -> usize {
    stored_fp
        .keys()
        .filter(|key| bsl_conventions::str_has_extension(&key.path, bsl_conventions::BSL_EXTENSION))
        .count()
}

/// [`stored_fingerprints_in`] over a file opened by path, for a test inspecting a database
/// it built by hand.
#[cfg(test)]
pub(crate) fn read_stored_fingerprints_with_roots(
    db_path: &Path,
) -> std::collections::HashMap<bsl_search::FileKey, [u8; 32]> {
    match rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    {
        Ok(conn) => crate::graph_db::stored_fingerprints_in(&conn),
        Err(_) => std::collections::HashMap::new(),
    }
}

#[cfg(test)]
mod module_total_tests {
    use super::bsl_module_total_filekeys;
    use bsl_search::FileKey;

    #[test]
    fn the_incremental_threshold_counts_case_variant_modules() {
        let mut stored = std::collections::HashMap::new();
        stored.insert(FileKey::configuration("CommonModules/A/Ext/Module.bsl"), [1u8; 32]);
        stored.insert(FileKey::configuration("CommonModules/B/Ext/Module.BSL"), [2u8; 32]);
        stored.insert(FileKey::configuration("CommonModules/B.xml"), [3u8; 32]);
        assert_eq!(
            bsl_module_total_filekeys(&stored),
            2,
            "Module.BSL — модуль и участвует в знаменателе порога"
        );
    }
}

#[cfg(test)]
mod vector_lifecycle_tests;

#[cfg(test)]
mod tests {

    #[test]
    fn run_load_finishes_the_journal_with_its_real_operation_error() {
        use tracing_subscriber::prelude::*;

        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Visitor<'a>(&'a mut Vec<serde_json::Value>);
                impl tracing::field::Visit for Visitor<'_> {
                    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {
                    }

                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "record" {
                            self.0.push(serde_json::from_str(value).unwrap());
                        }
                    }
                }
                if event.metadata().target() == bsl_search::lifecycle::TARGET {
                    event.record(&mut Visitor(&mut self.0.lock().unwrap()));
                }
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        fs::write(root.join("bsl-analyzer.toml"), "[source\n").unwrap();
        let graph = GraphState::for_workspace(root.to_path_buf());
        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        test_utils::with_subscriber(
            tracing_subscriber::registry().with(Capture(records.clone())),
            || graph.run_load(false),
        );
        // tracing-core briefly upgrades every registered dispatcher while another test thread
        // registers a callsite, so the subscriber may still be shared here; take the records.
        let records = std::mem::take(&mut *records.lock().unwrap());
        let terminal = records
            .iter()
            .find(|record| record["kind"] == "mutation_summary" && record["outcome"] == "failed")
            .expect("the graph operation ends with the typed failure outcome");
        let failure = records
            .iter()
            .find(|record| {
                record["kind"] == "graph_operation"
                    && record["graph"]["result"] == "operation_error"
            })
            .expect("the graph failure observation is present");
        assert_eq!(terminal["operation_id"], failure["operation_id"]);
        assert!(!records.iter().any(|record| {
            record["kind"] == "mutation_summary" && record["outcome"] == "completed"
        }));
    }

    #[test]
    fn a_budget_backup_operation_error_with_new_hub_fact_keeps_the_old_publication() {
        use tracing_subscriber::prelude::*;

        struct Capture(std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Visitor<'a>(&'a mut Vec<serde_json::Value>);
                impl tracing::field::Visit for Visitor<'_> {
                    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {
                    }

                    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                        if field.name() == "record" {
                            self.0.push(serde_json::from_str(value).unwrap());
                        }
                    }
                }
                if event.metadata().target() == bsl_search::lifecycle::TARGET {
                    event.record(&mut Visitor(&mut self.0.lock().unwrap()));
                }
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let initial = hub.seq();
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let hook_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_calls_for_hook = hook_calls.clone();
        let deliver_fact = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let deliver_fact_for_hook = deliver_fact.clone();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_backup_destination_hook_for_test(Arc::new(move |connection| {
            hook_calls_for_hook.fetch_add(1, Ordering::SeqCst);
            connection.pragma_update(None, "max_page_count", 1).unwrap();
            if !deliver_fact_for_hook.swap(true, Ordering::SeqCst) {
                let before = hook_hub.seq();
                write(
                    &hook_root,
                    "CommonModules/Сервер/Ext/Module.bsl",
                    "&НаСервере\nФункция Считать() Экспорт\nВозврат 3;\nКонецФункции",
                );
                crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
            }
        }));
        graph.ensure_loading();
        wait_ready(&graph);
        let db = graph.graph_db_path().unwrap();
        let base = publication_base(&db).unwrap();
        let full_builds = graph.full_builds_started.load(Ordering::SeqCst);
        graph.inject_next_patch_budget_for_test();
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции",
        );
        crate::graph::test_support::wait_for_hub_seq_above(&hub, initial);

        let records = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        test_utils::with_subscriber(
            tracing_subscriber::registry().with(Capture(records.clone())),
            || graph.run_load(true),
        );
        // tracing-core briefly upgrades every registered dispatcher while another test thread
        // registers a callsite, so the subscriber may still be shared here; take the records.
        let records = std::mem::take(&mut *records.lock().unwrap());

        assert_eq!(hook_calls.load(Ordering::SeqCst), 1, "the failed candidate is not retried");
        assert_eq!(publication_base(&db).unwrap(), base);
        assert_eq!(stored_revision(&db), 1);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), full_builds);
        let snapshot = graph.snapshot().expect("the old publication remains readable");
        assert_eq!(snapshot.generation, 1);
        drop(snapshot);

        let terminal = records
            .iter()
            .find(|record| record["kind"] == "mutation_summary" && record["outcome"] == "failed")
            .expect("the owning reload finishes as a failure");
        let operation_error = records
            .iter()
            .find(|record| {
                record["kind"] == "graph_operation"
                    && record["graph"]["result"] == "operation_error"
            })
            .expect("the original SQLite error reaches the graph owner journal");
        let sql_budget = records
            .iter()
            .find(|record| {
                record["kind"] == "graph_operation"
                    && record["graph"]["reason"] == "sql_budget"
                    && record["graph"]["stage"] == "patch_sql"
            })
            .expect("the SQL budget has its own bounded journal observation");
        assert_eq!(terminal["operation_id"], operation_error["operation_id"]);
        assert_eq!(terminal["operation_id"], sql_budget["operation_id"]);
        assert!(!records.iter().any(|record| {
            record["kind"] == "graph_operation"
                && record["graph"]["result"] == "started"
                && record["graph"]["stage"] == "projection"
        }));
        hub.shutdown();
    }

    #[test]
    fn workspace_cache_scope_graph_candidate_drift_rolls_back_before_publish() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let project = crate::project::at(root).unwrap();
        let cache_parent = stdx::test_temp::tempdir().unwrap();
        let cache = crate::cache::WorkspaceCacheLayout::for_project(
            &project,
            Some(&cache_parent.path().join("cache")),
            cache_parent.path(),
            None,
        )
        .unwrap();
        cache.ensure().unwrap();
        let owners = crate::state::OwnerStop::default();
        let transport = tokio_util::sync::CancellationToken::new();
        let root_for_hook = root.to_path_buf();
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_owner_stop(owners.clone())
            .with_scope_transport_stop(transport.clone())
            .with_build_candidate_hook_for_test(Arc::new(move |_| {
                fs::write(
                    root_for_hook.join("bsl-analyzer.toml"),
                    "[source]\nexclude = [\"generated\"]\n",
                )
                .unwrap();
            }));
        let snapshot = crate::graph::ProjectSnapshot::load_excluding(root, &cache.exclusions(root));
        let pre = crate::graph::universe::ScannedUniverse::scan_project(&snapshot);

        let error = build_and_publish_scanned_inner(
            root,
            &snapshot,
            &pre,
            1,
            &graph,
            None,
            BuildCoherence::begin(&graph),
        )
        .err()
        .expect("scope drift during candidate build is terminal");
        assert!(!matches!(error.reason, LoadFailureReason::TransientRefusal));
        assert!(!cache.graph_db_path().exists(), "the candidate was not renamed into the old leaf");
        assert!(!cache.graph_candidate_path().exists(), "the drifted candidate was rolled back");
        assert!(owners.is_stopped());
        assert!(transport.is_cancelled());
    }

    /// A panic in the builder unwinds past the temp database into the loader's `catch_unwind`,
    /// which logs and gives up. Nothing after that knows the name — each build takes a fresh
    /// one — so the file has to be released on the way out or it stays for good.
    #[test]
    fn a_temp_build_file_is_removed_when_the_build_unwinds() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("bsl-graph.db.building.1.0");
        std::fs::write(&path, b"a build in progress").unwrap();

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _cleanup = super::TempBuildFile(path.clone());
            panic!("the builder panicked");
        }));

        assert!(unwound.is_err(), "the panic must still reach the caller");
        assert!(!path.exists(), "the temp database outlived the build that owned it");
    }
    use super::super::input::{enumerate_bsl_files, load_workspace_db, scan_roots};
    use super::super::scan::{
        classify_changes_with_roots, scan_file_stats, scan_stats_over_roots, FileStat,
        WorkspaceDiff,
    };
    use super::super::test_support::{
        meta_string, published_report, sample_workspace, seed_cache, wait_ready, wait_until,
        wait_until_within, write, write_common_module, write_extension_config,
        write_extension_workspace,
    };
    use super::*;
    use crate::graph_db::{build_graph_database, update_graph_database_bodies};
    use ide::Analysis;
    use rusqlite::Connection;
    use std::collections::HashSet;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};
    use walkdir::WalkDir;

    fn graph_projection(path: &Path) -> (Vec<String>, Vec<String>) {
        let connection = Connection::open(path).unwrap();
        let collect = |sql: &str, columns: usize| {
            let mut statement = connection.prepare(sql).unwrap();
            statement
                .query_map([], |row| {
                    (0..columns)
                        .map(|index| {
                            row.get::<_, rusqlite::types::Value>(index)
                                .map(|value| format!("{value:?}"))
                        })
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map(|parts| parts.join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        (
            collect(
                "SELECT id,kind,name,qualified,module,file_root_id,file_path,name_offset,sig_end,src_start,src_end,dispatch,is_export,addressable FROM nodes ORDER BY id",
                14,
            ),
            collect(
                "SELECT from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses FROM edges ORDER BY from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses",
                8,
            ),
        )
    }

    fn build_cold_graph(root: &Path, out: &Path) {
        let exclusions = crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &exclusions);
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_graph_database(
            &project,
            &universe,
            out,
            GRAPH_BUILD_BATCH,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "cold-test".to_owned(),
                publication_id: "cold-test".to_owned(),
            },
        )
        .unwrap();
    }

    /// A copy of the published graph restamped as the next publication, for a stand that
    /// installs a replacement without building one.
    fn next_publication_beside(path: &Path) -> (PathBuf, crate::graph_db::GraphFp) {
        let candidate = path.with_file_name("bsl-graph.pending.db");
        fs::copy(path, &candidate).unwrap();
        let conn = Connection::open(&candidate).unwrap();
        conn.execute_batch(
            "UPDATE meta SET value = '8' WHERE key = 'revision';
             UPDATE meta SET value = 'test-2' WHERE key = 'publication_id';",
        )
        .unwrap();
        drop(conn);
        let fingerprint = GraphDb::open(&candidate).unwrap().freshness_token().unwrap().1;
        (candidate, fingerprint)
    }

    /// Until a read that waits for no handle is turned away with `Busy`: from then on the
    /// replacement's pause holds admission. Each refusal costs the admission wait, so these
    /// stands fit inside the installation wait only on a machine that keeps pace, which is
    /// why they are timing-contract tests.
    fn wait_for_the_pause(graph: &GraphState) {
        wait_until(graph, "the replacement to pause admission", || {
            graph.store.read(None, Duration::ZERO, |_| ())
                == Err(crate::graph::GraphReadError::Busy)
        });
    }

    /// A replacement waits for the read in flight: that read keeps answering its own
    /// generation, new reads are held back meanwhile, and once it returns the file is replaced
    /// and the next generation is served — from the file itself, with no copy for the reads.
    #[test]
    #[cfg_attr(
        not(timing_contract),
        ignore = "необязательный тест: the stand must finish inside the installation wait; запуск: CARGO_TARGET_DIR=target-timing RUSTFLAGS='--cfg timing_contract' cargo test --workspace"
    )]
    fn a_replacement_waits_for_a_held_read_then_serves_the_next_generation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        let path = graph_db_path(root);
        let (candidate, fingerprint) = next_publication_beside(&path);

        let held = graph.snapshot().expect("a read in flight");
        let publisher = {
            let (graph, candidate, path) = (graph.clone(), candidate.clone(), path.clone());
            std::thread::spawn(move || {
                publish_or_discard(&graph, &candidate, &path, Some("test-1"), true)
            })
        };
        wait_for_the_pause(&graph);
        assert!(!publisher.is_finished(), "the replacement waits for the read in flight");
        assert_eq!(
            graph.store.read(None, Duration::from_millis(50), |_| ()),
            Err(crate::graph::GraphReadError::Busy),
            "a new read is held back meanwhile"
        );
        assert_eq!(held.graph.freshness_token().unwrap().0, 7, "the old read stays whole");
        drop(held);

        let Replaced::Done(pause) = publisher.join().unwrap().unwrap() else {
            panic!("the returned read let the replacement through");
        };
        let prepared =
            open_installed_replacement(&graph, 8, fingerprint, false, &path, pause).unwrap();
        assert!(matches!(
            graph.install_prepared_snapshot(
                prepared,
                Published {
                    generation: 8,
                    fingerprint,
                    stale: false,
                    reload: ReloadState::Idle,
                    force_stale: false,
                    search_roots: None,
                    observed_through: Some(0),
                },
                GraphStatus::Ready { files: 0 },
                None,
                None,
                crate::graph::debt::RecoveryPublicationProof::without_coverage(8),
            ),
            LeaseOperationOutcome::Applied(())
        ));
        assert_eq!(graph.read(|snapshot| snapshot.generation()), Ok(8));
        assert!(!candidate.exists(), "the replacement was renamed, not copied");
    }

    /// Four reads in flight, one of them the search-context provider's, all finish against the
    /// old generation before the replacement is renamed in.
    #[test]
    #[cfg_attr(
        not(timing_contract),
        ignore = "необязательный тест: the stand must finish inside the installation wait; запуск: CARGO_TARGET_DIR=target-timing RUSTFLAGS='--cfg timing_contract' cargo test --workspace"
    )]
    fn a_replacement_waits_for_four_concurrent_reads() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let path = graph_db_path(root);
        let (candidate, _) = next_publication_beside(&path);

        let mut held: Vec<_> =
            (0..3).map(|_| graph.snapshot().expect("a read in flight")).collect();
        let provider =
            graph.store.checkout(None, Duration::from_millis(50)).expect("provider read");
        let publisher = {
            let (graph, candidate, path) = (graph.clone(), candidate.clone(), path.clone());
            std::thread::spawn(move || {
                publish_or_discard(&graph, &candidate, &path, Some("test-1"), true)
            })
        };
        wait_for_the_pause(&graph);
        // The replacement is released only by the last of the four.
        for snapshot in held.drain(..) {
            std::thread::sleep(Duration::from_millis(150));
            assert!(!publisher.is_finished(), "the replacement waits for every read");
            assert_eq!(snapshot.graph.freshness_token().unwrap().0, 7, "the old read stays whole");
            drop(snapshot);
        }
        std::thread::sleep(Duration::from_millis(150));
        assert!(!publisher.is_finished(), "the fourth read still holds the replacement");
        assert_eq!(provider.graph.freshness_token().unwrap().0, 7);
        drop(provider);
        assert!(matches!(publisher.join().unwrap().unwrap(), Replaced::Done(_)));
    }

    /// A request arriving during the pause waits for admission about two seconds, not for the
    /// whole installation wait, and then gets `Busy` while the replacement is still pending.
    #[test]
    #[cfg_attr(
        not(timing_contract),
        ignore = "необязательный тест: the stand must finish inside the installation wait; запуск: CARGO_TARGET_DIR=target-timing RUSTFLAGS='--cfg timing_contract' cargo test --workspace"
    )]
    fn a_read_during_the_pause_is_refused_after_the_admission_wait() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let path = graph_db_path(root);
        let (candidate, _) = next_publication_beside(&path);

        let held = graph.snapshot().expect("a read in flight");
        let publisher = {
            let (graph, candidate, path) = (graph.clone(), candidate.clone(), path.clone());
            std::thread::spawn(move || {
                publish_or_discard(&graph, &candidate, &path, Some("test-1"), true)
            })
        };
        wait_for_the_pause(&graph);
        let started = std::time::Instant::now();
        let outcome = graph.store.read(None, Duration::from_millis(50), |_| ());
        let waited = started.elapsed();
        assert_eq!(outcome, Err(crate::graph::GraphReadError::Busy));
        assert!(waited >= Duration::from_millis(1900), "it waited for admission: {waited:?}");
        assert!(waited < Duration::from_millis(3500), "but not for the whole wait: {waited:?}");
        drop(held);
        assert!(matches!(publisher.join().unwrap().unwrap(), Replaced::Done(_)));
    }

    /// A read that outlasts the installation wait keeps the old graph serving: nothing is
    /// renamed, the prepared replacement stays for the next attempt, and lending resumes.
    #[test]
    fn a_read_outlasting_the_wait_keeps_the_old_graph_and_the_replacement() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let path = graph_db_path(root);
        let (candidate, _) = next_publication_beside(&path);

        let held = graph.snapshot().expect("a read that will not finish in time");
        let started = std::time::Instant::now();
        let outcome = publish_or_discard(&graph, &candidate, &path, Some("test-1"), true).unwrap();
        assert!(matches!(outcome, Replaced::ReadersBusy), "{outcome:?}");
        assert!(started.elapsed() >= INSTALL_READERS_WAIT, "it waited out the whole bound");
        assert!(candidate.exists(), "the replacement is kept, not rebuilt later");
        assert_eq!(meta_string(&path, "revision"), "7", "nothing was renamed");
        drop(held);
        assert_eq!(graph.read(|snapshot| snapshot.generation()), Ok(7), "the old graph serves on");
    }

    /// A full build writes one replacement next to the graph and renames it in: it is counted
    /// as written, nothing is copied for it, and neither it nor its marker nor a temporary
    /// file is left behind.
    #[test]
    fn a_full_build_writes_one_counted_replacement_and_leaves_nothing_behind() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let before = crate::graph_db::copy_audit();
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let after = crate::graph_db::copy_audit();
        assert!(after.candidates > before.candidates, "the replacement was counted");
        let size = fs::metadata(graph_db_path(root)).unwrap().len();
        assert!(after.candidate_bytes >= before.candidate_bytes + size);
        let leftovers: Vec<_> = fs::read_dir(graph_db_path(root).parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("pending") || name.contains(".building."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// Put the seeded graph where a build would have left its replacement before installing
    /// it, with a marker naming what it was prepared from.
    fn leave_a_candidate(root: &Path, marker: Option<&str>) -> PathBuf {
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let path = graph_db_path(root);
        let candidate = path.with_file_name("bsl-graph.pending.db");
        fs::rename(&path, &candidate).unwrap();
        if let Some(marker) = marker {
            fs::write(candidate_marker_path(&candidate), marker).unwrap();
        }
        candidate
    }

    /// A replacement prepared from the same publication and sources, left when the process
    /// stopped before installing it, is installed instead of built again.
    #[test]
    fn a_replacement_left_before_installation_is_installed_without_rebuilding() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let format = crate::graph_db::SCHEMA_VERSION;
        leave_a_candidate(
            root,
            Some(&format!(r#"{{"format":{format},"base":null,"complete":true}}"#)),
        );
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 0, "nothing was built");
        assert_eq!(graph.read(|snapshot| snapshot.generation()), Ok(7), "the one left is served");
    }

    /// A replacement another builder still holds — a superseded owner whose build outlived its
    /// hold on the graph — is not touched until that builder lets it go.
    #[test]
    fn a_replacement_held_by_another_builder_is_waited_for() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let candidate = graph_db_path(root).with_file_name("bsl-graph.pending.db");
        fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        let held = crate::workspace_lease::ExclusiveFileLock::try_acquire(
            &candidate.with_file_name("bsl-graph.replacement.lock"),
        )
        .unwrap()
        .expect("nobody else holds the replacement");
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        // A build that should not start is an absence. Only the timing profile waits a window
        // out for it; the reading itself holds at any moment.
        if cfg!(timing_contract) {
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 0, "nothing was built");
        assert!(!candidate.exists(), "the held replacement is left alone");
        drop(held);
        wait_ready(&graph);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
    }

    /// A replacement whose build stopped before it was checked and synced is built again,
    /// however finished its rows look.
    #[test]
    fn an_unfinished_replacement_is_rebuilt_over() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let format = crate::graph_db::SCHEMA_VERSION;
        leave_a_candidate(root, Some(&format!(r#"{{"format":{format},"base":null}}"#)));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1, "it was built again");
    }

    /// A walk that could not read everything proves nothing by an equal fingerprint, so a
    /// replacement left earlier is not installed on its word.
    #[cfg(unix)]
    #[test]
    fn a_replacement_is_not_reused_over_an_unclean_walk() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hidden = root.join("CommonModules").join("Hidden");
        fs::create_dir_all(&hidden).unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&hidden).is_ok() {
            // Privileged: nothing is unreadable to this process.
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let format = crate::graph_db::SCHEMA_VERSION;
        leave_a_candidate(
            root,
            Some(&format!(r#"{{"format":{format},"base":null,"complete":true}}"#)),
        );
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let built = graph.full_builds_started.load(Ordering::SeqCst);
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(built, 1, "it was built again");
    }

    /// A replacement of this program's, prepared from another publication, is written over by
    /// the next build rather than installed.
    #[test]
    fn a_stale_replacement_of_this_program_is_rebuilt_over() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let format = crate::graph_db::SCHEMA_VERSION;
        leave_a_candidate(root, Some(&format!(r#"{{"format":{format},"base":"elsewhere-1"}}"#)));
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1, "it was built again");
    }

    /// A file at the replacement's place that cannot be shown to be this program's is neither
    /// used nor written over: the build stops and says where it is.
    #[test]
    fn a_replacement_of_unknown_origin_blocks_the_build() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let candidate = leave_a_candidate(root, None);
        let before = fs::read(&candidate).unwrap();
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_until(&graph, "the build to be refused", || {
            matches!(graph.status(), GraphStatus::Failed(_))
        });
        assert!(
            matches!(graph.status(), GraphStatus::Failed(message) if message.contains("unknown origin")),
            "{:?}",
            graph.status()
        );
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 0);
        assert_eq!(fs::read(&candidate).unwrap(), before, "it is left as it was");
    }

    /// A database of a newer format belongs to a newer program: this one neither reads it, nor
    /// spends a build on replacing it, nor renames anything over it.
    #[test]
    fn a_newer_database_format_is_neither_built_over_nor_replaced() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let path = graph_db_path(root);
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [(crate::graph_db::SCHEMA_VERSION + 1).to_string()],
            )
            .unwrap();
        let before = fs::read(&path).unwrap();

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_until(&graph, "the load to be refused", || {
            matches!(graph.status(), GraphStatus::Failed(_))
        });
        assert!(
            matches!(graph.status(), GraphStatus::Failed(message) if message.contains("newer")),
            "{:?}",
            graph.status()
        );
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 0, "no build was spent");
        assert_eq!(fs::read(&path).unwrap(), before, "the newer database is untouched");

        let temp = graph_build_path(&path);
        fs::write(&temp, b"candidate").unwrap();
        let error = publish_or_discard(&graph, &temp, &path, None, false).unwrap_err();
        assert_eq!(error.reason, LoadFailureReason::OperationError);
        assert!(!temp.exists(), "the refused build is discarded");
        assert_eq!(fs::read(&path).unwrap(), before, "and nothing is renamed over it");
    }

    /// A warm cache produced by the previous projection rules cannot be adopted even
    /// when file fingerprints match: the graph is rebuilt through the existing schema gate.
    #[test]
    fn previous_projection_format_is_rebuilt_before_serving() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let path = graph_db_path(root);
        Connection::open(&path)
            .unwrap()
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [(crate::graph_db::SCHEMA_VERSION - 1).to_string()],
            )
            .unwrap();

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
        assert_eq!(
            meta_string(&path, "schema_version"),
            crate::graph_db::SCHEMA_VERSION.to_string()
        );
    }

    /// A build replaces exactly the publication it was prepared from. Another one standing at
    /// the shared path by the rename makes the build stale, not the new answer.
    #[test]
    fn a_build_prepared_from_a_replaced_database_is_not_published() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, crate::graph::scan::workspace_fingerprint(root));
        let path = graph_db_path(root);
        let before = fs::read(&path).unwrap();
        let graph = GraphState::for_workspace(root.to_path_buf());
        let temp = graph_build_path(&path);

        fs::write(&temp, b"candidate").unwrap();
        let error = publish_or_discard(&graph, &temp, &path, Some("another-1"), false).unwrap_err();
        assert_eq!(error.reason, LoadFailureReason::TransientRefusal, "{}", error.message);
        assert!(!temp.exists());
        assert_eq!(fs::read(&path).unwrap(), before);

        fs::write(&temp, b"candidate").unwrap();
        publish_or_discard(&graph, &temp, &path, Some("test-1"), false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"candidate", "its own base is replaced");
    }

    /// Two publications of the same content are two publications; a database served again as
    /// it stands is the same one.
    #[test]
    fn every_publication_has_its_own_identity_and_a_reused_one_keeps_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let path = graph_db_path(root);
        let load = || {
            let graph = GraphState::for_workspace(root.to_path_buf());
            graph.ensure_loading();
            wait_ready(&graph);
        };

        load();
        let built = meta_string(&path, "publication_id");
        let fingerprint = meta_string(&path, "fingerprint");
        load();
        assert_eq!(meta_string(&path, "publication_id"), built, "a reused database keeps it");

        Connection::open(&path)
            .unwrap()
            .execute("UPDATE meta SET value = '1' WHERE key = 'force_stale'", [])
            .unwrap();
        load();
        assert_eq!(meta_string(&path, "fingerprint"), fingerprint, "the same content");
        assert_ne!(meta_string(&path, "publication_id"), built, "is published anew");
    }

    /// The fused pass writes the search rows itself, so it must key them the way the rest of the
    /// index does: a module of a declared extension belongs to that extension, not to the
    /// configuration and not to nowhere. Dropping it (the old behaviour) leaves the extension out
    /// of a fused cold boot entirely, and the deletion reconcile cannot put it back — it only
    /// removes.
    #[test]
    fn the_fused_writer_keys_each_module_by_its_own_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = dir.path().join("outside-ext");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let configuration_module = configuration.join("A.bsl");
        let extension_module = extension.join("B.bsl");
        fs::write(&configuration_module, "Процедура Первая()\nКонецПроцедуры").unwrap();
        fs::write(&extension_module, "Процедура Вторая()\nКонецПроцедуры").unwrap();
        let outsider = dir.path().join("nowhere").join("C.bsl");
        fs::create_dir_all(outsider.parent().unwrap()).unwrap();
        fs::write(&outsider, "Процедура Третья()\nКонецПроцедуры").unwrap();

        let mut engine = bsl_search::SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (roots, _rejected) = bsl_search::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        let extension_key = roots
            .root_of(&extension_module, &extension_module.canonicalize().unwrap())
            .expect("the extension's module has an owner");
        engine.set_workspace_roots(roots);

        let row = |path: &std::path::Path, symbol: &str| ide::ChunkRow {
            path: path.to_string_lossy().replace('\\', "/"),
            symbol: symbol.to_owned(),
            kind: bsl_search::ChunkKind::Procedure,
            is_export: false,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: format!("Процедура {symbol}()\nКонецПроцедуры"),
            graph_context: None,
        };
        {
            let mut writer = FusedChunkWriter::new(
                &mut engine,
                configuration.clone(),
                crate::workspace_lease::WorkspaceLease::unmanaged(),
            );
            ide::FusedChunkSink::emit_chunks(
                &mut writer,
                &[
                    row(&configuration_module, "Первая"),
                    row(&extension_module, "Вторая"),
                    row(&outsider, "Третья"),
                ],
            )
            .expect("the sink writes its batch");
        }

        let rows: Vec<(String, String)> = engine
            .store()
            .all_files_in_collection("code")
            .unwrap()
            .into_iter()
            .map(|(key, _hash)| (key.root_id, key.path))
            .collect();
        assert!(
            rows.contains(&(String::new(), "A.bsl".to_owned())),
            "the configuration's module keeps its key: {rows:?}",
        );
        assert!(
            rows.contains(&(extension_key.root_id.clone(), extension_key.path.clone())),
            "the extension's module is written under its own root: {rows:?}",
        );
        assert!(
            !rows.iter().any(|(_, path)| path.ends_with("C.bsl")),
            "a module under no registered root is still not this index's business: {rows:?}",
        );
        // The fused writer is one of the index-write paths: the spelling it reached each
        // module through is recorded beside the key, so a removal arriving as that path finds
        // it (github#192).
        assert_eq!(
            engine.store().path_spelling_key(&extension_module.to_string_lossy(), "code").unwrap(),
            Some(extension_key.clone()),
            "the fused writer records the spelling it reached the module through",
        );
    }

    /// BUD-02. A fused build reports the outcome of the admission it was granted, and the
    /// ticket is what says which accounts paid for it.
    ///
    /// The ticket is TAKEN out of the slot the moment the build starts and carried for as long
    /// as it runs. A failure recorded after that carry has been dropped finds an empty slot and
    /// names the primary lane by default — so a build only the marks financed came back as a
    /// primary failure and minted a retry budget nothing had bought.
    #[test]
    fn a_failed_fused_build_answers_for_the_accounts_that_paid() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        let mut engine = bsl_search::SearchEngine::fts_only(&cache.search_db_path()).unwrap();

        // Marks nobody consumed, and nothing else at all: the one lane that can pay here.
        {
            let mut debt = lock_recover(&graph.debt);
            debt.place_marks(std::time::Instant::now(), 5, 1);
            debt.settle_marks(std::time::Instant::now(), false);
        }
        assert!(graph.try_begin_external_build(), "the boot takes the claim");
        assert_eq!(
            graph.claimed_ticket().expect("the claim granted a mandate").sponsors,
            super::super::debt::Sponsors { primary: false, marks: true },
            "the stand needs an admission only the marks paid for",
        );

        // The install is refused, so the build ends the way a fenced one does.
        graph.refused_installs.store(1, std::sync::atomic::Ordering::SeqCst);
        let failure = graph
            .run_fused_cold_build(&mut engine, root, 0)
            .expect_err("a refused install ends the fused build");
        assert!(!matches!(failure.reason, LoadFailureReason::Superseded), "{failure}");

        assert!(
            matches!(graph.status(), GraphStatus::Failed(_)),
            "the build holding the mandate reported no outcome of its own: {:?}",
            graph.status(),
        );
        assert!(
            !lock_recover(&graph.debt).owes_failed(),
            "the outcome of a marks-sponsored build minted a primary retry budget",
        );
        lease.release();
    }

    /// A load attempted after the workspace was let go says the workspace was released, not
    /// that the file is momentarily held elsewhere.
    #[test]
    fn a_load_after_the_workspace_was_released_says_so() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        lease.release();
        wait_until(&graph, "the file to be let go", || graph.released());

        graph.run_load(false);

        assert!(
            matches!(graph.status(), GraphStatus::Failed(message) if message.contains("released")),
            "{:?}",
            graph.status()
        );
    }

    /// A claim nobody will build on is given back.
    ///
    /// The warm-cache path takes the external claim, publishes the database already on disk
    /// and returns — nothing takes the ticket afterwards. Left in the slot it reads as a build
    /// in flight for the rest of the generation: every decision returns early, so no retry, no
    /// comparison and, above all, no recovery probe ever runs for a publication whose own
    /// metadata says it could not read everything.
    #[test]
    fn a_warm_cache_publication_gives_its_claim_back() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());

        // A real build first, so there is a cache to reuse.
        graph.ensure_loading();
        wait_ready(&graph);

        // The boot of the next generation: an idle graph over that cache.
        let next = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        assert!(next.try_begin_external_build(), "the boot takes the claim");
        assert!(
            matches!(next.try_publish_cached(root, 0), super::PublishAttemptOutcome::Published),
            "the stand needs the cache to be reusable",
        );

        assert!(
            next.claimed_ticket().is_none(),
            "the finished cache path left its grant in the slot",
        );
        assert!(lock_recover(&next.inner).building.is_none(), "and nothing is carrying it either",);
        lease.release();
    }

    /// A boot whose cached publication is refused gives its claim back with the failure.
    ///
    /// The boot takes the claim itself and no builder takes the ticket afterwards. The success
    /// path gave it back; every refusal returned with it still in the slot, and the slot reads
    /// as a build in flight — so the retry the refusal scheduled could not be started by the
    /// request or the boot entry that exist to start it. Both cached branches: the fresh cache
    /// and the stale one served while a catch-up runs.
    #[test]
    fn a_refused_boot_publication_gives_its_claim_back() {
        refused_boot_publication_gives_its_claim_back(false);
    }

    /// [`a_refused_boot_publication_gives_its_claim_back`] on the stale cache the boot serves
    /// while its catch-up runs.
    #[test]
    fn a_refused_stale_boot_publication_gives_its_claim_back() {
        refused_boot_publication_gives_its_claim_back(true);
    }

    fn refused_boot_publication_gives_its_claim_back(stale: bool) {
        let which = if stale { "stale cache" } else { "fresh cache" };
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let mut fingerprint = super::super::scan::workspace_fingerprint(root);
        if stale {
            fingerprint.files = fingerprint.files.wrapping_add(1);
        }
        seed_cache(root, fingerprint);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let graph = GraphState::for_workspace(root.to_path_buf());
        let mut engine = bsl_search::SearchEngine::fts_only(&cache.search_db_path()).unwrap();

        graph.refused_installs.store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            graph.start_workspace_graph(&mut engine, root),
            super::super::types::FusedStartup::Standalone
        ));
        assert_eq!(
            graph.refused_installs.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{which}: the fixture needs the boot's own install to be the refused one",
        );
        assert!(
            matches!(graph.status(), GraphStatus::Failed(_)),
            "{which}: the refusal is the boot's outcome: {:?}",
            graph.status(),
        );
        assert!(!graph.build_in_flight(), "{which}: the refused boot left its grant in the slot",);

        assert_eq!(
            graph.debt_standing(std::time::Instant::now()).failed,
            Some(super::super::debt::Ripeness::Now),
            "{which}: the fixture needs the refusal's retry due now",
        );
        graph.ensure_first_build();
        wait_until(&graph, "the retry a request asked for to start", || {
            !matches!(graph.status(), GraphStatus::Failed(_))
        });
        wait_ready(&graph);
    }

    /// The point-patch path records `published` for a patch that was installed, and not for one
    /// whose install was refused.
    ///
    /// Each half on a workspace of its own: a refused patch has already renamed its database
    /// into place, so the same edit is no longer a body-only change against it.
    #[cfg(not(windows))]
    #[test]
    fn an_incremental_patch_is_recorded_published_only_once_installed() {
        let body_edited = || {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            sample_workspace(&root);
            let graph = GraphState::for_workspace(root.clone());
            graph.ensure_loading();
            wait_ready(&graph);
            write(
                &root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nЗначение = 1;\nВозврат Значение;\nКонецФункции",
            );
            lock_recover(&graph.incremental_decisions).clear();
            (dir, root, graph)
        };

        let (_refused_dir, root, graph) = body_edited();
        graph.refused_installs.store(1, std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            graph.try_incremental_reload(&root, 2, 0),
            PublishAttemptOutcome::Refused(_)
        ));
        let refused = lock_recover(&graph.incremental_decisions).clone();
        assert!(
            !refused.contains(&"published"),
            "a patch whose install was refused was recorded as published: {refused:?}",
        );

        let (_installed_dir, root, graph) = body_edited();
        assert!(matches!(
            graph.try_incremental_reload(&root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        let installed = lock_recover(&graph.incremental_decisions).clone();
        assert!(
            installed.contains(&"published"),
            "an installed patch was not recorded as published: {installed:?}",
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn readability_flip_between_profile_and_patch_declines_patch_and_matches_full_rebuild() {
        let setup = || {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path().to_path_buf();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(&root, "Сервер", true, "  ");
            let ext = root.join("cfe/Расш");
            std::fs::create_dir_all(&ext).unwrap();
            std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
            declare_scoped_extension(&root, "Расш", "cfe/Расш");
            write_common_module(
                &ext,
                "Сервер",
                true,
                "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
            );
            write_common_module(
                &ext,
                "Вызов",
                true,
                "&НаСервере\nПроцедура Т() Экспорт\nСервер.П();\nКонецПроцедуры",
            );
            let graph = GraphState::for_workspace(root.clone());
            graph.ensure_loading();
            wait_ready(&graph);
            (dir, root, graph)
        };

        // Positive control: without a readability flip between profile and patch, the
        // body-only edit publishes incrementally and matches a full rebuild.
        {
            let (_dir, root, graph) = setup();
            let base_body = root.join("CommonModules/Сервер/Ext/Module.bsl");
            std::fs::write(&base_body, "\n ").unwrap();
            lock_recover(&graph.incremental_decisions).clear();
            assert!(matches!(
                graph.try_incremental_reload(&root, 2, 0),
                PublishAttemptOutcome::Published
            ));
            let decisions = lock_recover(&graph.incremental_decisions).clone();
            assert!(decisions.contains(&"published"), "control must publish patch: {decisions:?}");
            let (_, edges, _, _) = dump_data(&crate::cache::graph_db_path(&root));
            assert!(
                edges.iter().any(|e| e.contains("method/ext/Расш/common/Сервер/П")),
                "control must keep resolved extension call: {edges:?}"
            );
        }

        // Gate: between `recompute_module_profiles_aliased` and `compute_body_patch_with_metadata`,
        // swap the 2-byte readable body for `[0xff, 0xfe]` of identical length and restore `mtime`.
        // The patch MUST be declined into a full rebuild rather than publishing stale edges.
        {
            let (_dir, root, graph) = setup();
            let base_body = root.join("CommonModules/Сервер/Ext/Module.bsl");
            std::fs::write(&base_body, "\n ").unwrap();
            let saved_mtime = std::fs::metadata(&base_body).unwrap().modified().unwrap();
            let swap_path = base_body.clone();
            *lock_recover(&graph.after_profile_hook) = Some(Arc::new(move |_| {
                std::fs::write(&swap_path, [0xff, 0xfe]).unwrap();
                let file = std::fs::OpenOptions::new().write(true).open(&swap_path).unwrap();
                file.set_times(std::fs::FileTimes::new().set_modified(saved_mtime)).unwrap();
            }));
            lock_recover(&graph.incremental_decisions).clear();
            assert!(matches!(
                graph.try_incremental_reload(&root, 2, 0),
                PublishAttemptOutcome::FallBack
            ));
            let decisions = lock_recover(&graph.incremental_decisions).clone();
            assert!(
                decisions.contains(&"readability_changed_during_patch"),
                "readability flip must decline patch into fallback: {decisions:?}"
            );

            // Full rebuild on the same disk state bars the extension call.
            let full_db = root.join(".build/full-after-flip.db");
            let meta = crate::graph_db::GraphMeta {
                revision: 2,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_owned(),
                publication_id: "full-after-flip".to_owned(),
            };
            build_whole_graph(&root, &full_db, 2, &meta).expect("full rebuild");
            let (_, full_edges, _, _) = dump_data(&full_db);
            assert!(
                !full_edges.iter().any(|e| e.contains("common/Сервер/П")),
                "full rebuild must bar the call through the unreadable base body: {full_edges:?}"
            );
        }
    }

    #[test]
    fn superseded_fused_writer_stops_mutating() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        assert!(lease.owns_caches_now());
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        let mut engine = bsl_search::SearchEngine::fts_only(&cache.search_db_path()).unwrap();

        let newer = std::sync::Arc::new(std::sync::Mutex::new(None));
        let newer_from_hook = std::sync::Arc::clone(&newer);
        let cache_from_hook = cache.clone();
        FUSED_FILE_COMMITTED_HOOK.with(|hook| {
            hook.replace(Some(Box::new(move || {
                let claim = crate::workspace_lease::WorkspaceLease::claim_cache(&cache_from_hook);
                assert!(claim.owns_caches_now());
                *newer_from_hook.lock().unwrap() = Some(claim);
            })));
        });

        let error = graph
            .run_fused_cold_build(&mut engine, root, 0)
            .expect_err("takeover after the first file must stop fused ingest");
        assert!(error.to_string().contains("ownership was superseded"), "{error}");
        assert!(lease.is_superseded(), "the second file's fence observes the new owner");
        assert_eq!(
            engine.store().all_files_in_collection("code").unwrap().len(),
            1,
            "the first fenced file stays committed and the second is not written",
        );

        let graph_path = cache.graph_db_path();
        assert!(!graph_path.exists(), "the rejected build never replaces the canonical graph");
        assert!(
            fs::read_dir(graph_path.parent().unwrap()).unwrap().all(|entry| {
                !entry.unwrap().file_name().to_string_lossy().starts_with("bsl-graph.db.building.")
            }),
            "the rejected build removes its temp graph",
        );

        newer.lock().unwrap().take().unwrap().release();
    }

    #[test]
    fn superseded_build_is_discarded_after_owner_release() {
        struct RefusingSink;
        impl ide::FusedChunkSink for RefusingSink {
            fn emit_chunks(
                &mut self,
                _chunks: &[ide::ChunkRow],
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                Err(std::io::Error::other("ownership was refused").into())
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let old = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(old.clone());
        let canonical = cache.graph_db_path();
        let temp = graph_build_path(&canonical);
        let other_temp = graph_build_path(&canonical);
        assert_ne!(temp, other_temp, "same-process builds must not share a temporary database");
        fs::write(&other_temp, b"other-build-in-progress").unwrap();

        fs::write(&canonical, b"new-owner-graph").unwrap();
        fs::write(&temp, b"old-daemon-graph").unwrap();
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        assert!(!old.owns_caches_now());
        assert!(old.is_superseded());
        newer.release();

        publish_or_discard(&graph, &temp, &canonical, None, false).unwrap_err();
        assert_eq!(fs::read(&canonical).unwrap(), b"new-owner-graph");
        assert!(!temp.exists(), "normal refusal removes only this build's temp file");
        assert_eq!(fs::read(&other_temp).unwrap(), b"other-build-in-progress");

        let mut sink = RefusingSink;
        assert!(build_and_publish_graph_file(root, 1, &graph, Some(&mut sink)).is_err());
        assert_eq!(fs::read(&canonical).unwrap(), b"new-owner-graph");
        assert!(
            fs::read_dir(canonical.parent().unwrap()).unwrap().all(|entry| {
                let entry = entry.unwrap();
                entry.path() == other_temp
                    || !entry.file_name().to_string_lossy().starts_with("bsl-graph.db.building.")
            }),
            "fused failure removes its temp file and leaves the other build alone",
        );
        assert_eq!(fs::read(&other_temp).unwrap(), b"other-build-in-progress");
    }

    /// A drift that arrives while a build is running is recorded as a pending nudge and never
    /// delivered again — the hub batch that carried it is already acknowledged. If the build
    /// then fails, that signal is the only thing standing between the graph and a permanent
    /// `Failed`, and it must be spent exactly once, not re-armed for ever.
    #[test]
    fn fresh_nudge_during_failed_build_rearms_graph_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        lock_recover(&graph.inner).status = GraphStatus::Loading;
        graph.record_change_quietly(graph.observation());

        graph.record_load_failure(false, LoadFailure::operation("forced"));

        assert!(
            !matches!(graph.status(), GraphStatus::Failed(_)),
            "the change recorded during the build was dropped",
        );

        // The same change must not open a second epoch: spent when it was used, a drift that
        // arrived once would otherwise re-arm the graph after every later failure.
        lock_recover(&graph.inner).status = GraphStatus::Loading;
        graph.record_load_failure(false, LoadFailure::operation("forced again"));
        assert!(
            matches!(graph.status(), GraphStatus::Failed(_)),
            "the same signal re-armed the graph a second time",
        );
        assert!(
            graph.owes_change().is_some(),
            "the change itself is still owed: only a publication that observes it answers it",
        );
    }

    #[test]
    fn original_transient_arms_withheld_build_until_trigger() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        let temp = cache.root().join("transient.building");
        let canonical = cache.root().join("transient.db");
        fs::write(&temp, b"candidate").unwrap();

        let graph = graph.with_manual_builds();
        let clock = Arc::new(crate::test_clock::TestClock::default());
        let _virtual = crate::workspace_lease::VirtualLockWait::install(Arc::clone(&clock));
        let started = clock.now();

        let held = lease.hold_file_lock_once_for_test();
        let error = publish_or_discard(&graph, &temp, &canonical, None, false).unwrap_err();
        drop(held);

        assert_eq!(error.reason, LoadFailureReason::TransientRefusal);
        assert!(clock.now() > started, "the refusal was not the lock wait running out");
        graph.record_load_failure(false, error);
        assert!(graph.owes_failed());
        assert!(matches!(
            lease.publish_short(&mut (), |_| Ok::<_, std::convert::Infallible>(
                "ownership returned"
            )),
            LeaseOperationOutcome::Applied("ownership returned")
        ));
        assert!(!temp.exists());
        assert!(!canonical.exists());

        graph.ensure_loading();
        assert!(!matches!(graph.status(), GraphStatus::Failed(_)));
        let built = graph.run_next_build();
        assert!(matches!(built.status, GraphStatus::Ready { .. }), "{built:?}");
        assert!(!graph.owes_failed());
        assert_eq!(graph.queued_builds(), 0);
    }

    #[test]
    fn terminal_publish_refusals_do_not_rearm() {
        let released_dir = stdx::test_temp::tempdir().unwrap();
        let released_cache = crate::cache::WorkspaceCacheLayout::for_workspace(released_dir.path());
        released_cache.ensure().unwrap();
        let released_lease = crate::workspace_lease::WorkspaceLease::claim_cache(&released_cache);
        let released_graph = GraphState::for_workspace_with_cache(
            released_dir.path().to_path_buf(),
            released_cache.clone(),
        )
        .with_lease(released_lease.clone());
        released_lease.release();
        let released_temp = released_cache.root().join("released.building");
        fs::write(&released_temp, b"candidate").unwrap();
        let released_error = publish_or_discard(
            &released_graph,
            &released_temp,
            &released_cache.root().join("released.db"),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(released_error.reason, LoadFailureReason::Released);
        released_graph.record_load_failure(false, released_error);
        assert!(!released_graph.owes_failed());

        let superseded_dir = stdx::test_temp::tempdir().unwrap();
        let superseded_cache =
            crate::cache::WorkspaceCacheLayout::for_workspace(superseded_dir.path());
        superseded_cache.ensure().unwrap();
        let old = crate::workspace_lease::WorkspaceLease::claim_cache(&superseded_cache);
        let superseded_graph = GraphState::for_workspace_with_cache(
            superseded_dir.path().to_path_buf(),
            superseded_cache.clone(),
        )
        .with_lease(old.clone());
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache(&superseded_cache);
        let superseded_temp = superseded_cache.root().join("superseded.building");
        fs::write(&superseded_temp, b"candidate").unwrap();
        let superseded_error = publish_or_discard(
            &superseded_graph,
            &superseded_temp,
            &superseded_cache.root().join("superseded.db"),
            None,
            false,
        )
        .unwrap_err();
        assert_eq!(superseded_error.reason, LoadFailureReason::Superseded);
        superseded_graph.record_load_failure(false, superseded_error);
        assert!(!superseded_graph.owes_failed());
        newer.release();
    }

    #[test]
    fn operation_error_waits_for_fresh_work_without_losing_its_origin() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        let prepared = cache.root().join("prepared.building");
        fs::write(&prepared, b"candidate").unwrap();
        lease.fail_next_restamp_for_test();
        let error =
            publish_or_discard(&graph, &prepared, &cache.root().join("output.db"), None, false)
                .expect_err("a lease restamp failure is a real operation error");
        assert_eq!(error.reason, LoadFailureReason::OperationError);

        let held = lease.hold_file_lock_for_test();
        graph.record_load_failure(false, error);
        drop(held);

        assert!(graph.owes_failed());
        graph.drive();
        assert!(
            matches!(graph.status(), GraphStatus::Failed(_)),
            "an operation error must wait for fresh work rather than retry itself",
        );

        graph.nudge_rebuild();
        assert!(
            !matches!(graph.status(), GraphStatus::Failed(_)),
            "fresh work did not open a new epoch for the stopped budget",
        );
        wait_ready(&graph);
    }

    /// Driven through the real cold-build entry point, not through the walk it happens
    /// to call.
    ///
    /// A gate that scans a hand-built snapshot proves the mechanism and nothing about
    /// the caller: it stays green while the primary build path loads a snapshot with no
    /// exclusions at all, which is exactly the shape this defect had. The file count is
    /// the observable because it is what the build persists.
    #[test]
    fn a_cold_build_does_not_take_modules_from_its_own_cache() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone());

        let clean = build_and_publish_graph_file(root, 1, &graph, None).unwrap();
        // An uninstalled publication holds its file: it is let go before the next one replaces it.
        let clean_files = clean.files;
        drop(clean);

        // The same workspace, plus a module dropped inside the analyzer's own cache.
        crate::graph::test_support::write_common_module(
            &cache.root().join("vendor"),
            "Чужой",
            true,
            "&НаСервере\nФункция Чуж() Экспорт КонецФункции",
        );
        write(
            root,
            "CommonModules/Клиент/Ext/Module.bsl",
            "&НаКлиенте\nПроцедура Главная() Экспорт\nСервер.Считать();\nДополнительный.Extra();\nКонецПроцедуры",
        );
        let with_vendored = build_and_publish_graph_file(root, 2, &graph, None).unwrap();

        assert_eq!(
            with_vendored.files, clean_files,
            "a module under the cache entered the graph built from the workspace"
        );
    }

    #[test]
    fn fresh_and_cached_publication_paths_propagate_final_install_refusal() {
        let refuse_install = super::super::snapshot::refuse_snapshot_install_for_test;

        let fresh_dir = stdx::test_temp::tempdir().unwrap();
        let fresh_root = fresh_dir.path();
        sample_workspace(fresh_root);
        let fresh = GraphState::for_workspace(fresh_root.to_path_buf());
        let built = build_and_publish_graph_file(fresh_root, 1, &fresh, None).unwrap();
        refuse_install();
        let fresh_install = fresh.install_prepared_snapshot(
            built.prepared,
            Published {
                generation: 1,
                fingerprint: built.fingerprint,
                stale: false,
                reload: ReloadState::Idle,
                force_stale: built.force_stale,
                search_roots: built.search_roots,
                observed_through: Some(0),
            },
            GraphStatus::Ready { files: built.files },
            None,
            None,
            built.recovery,
        );
        assert!(matches!(
            fresh_install,
            LeaseOperationOutcome::OperationError(LeaseOperationError::Operation(
                SnapshotInstallError::Changed
            ))
        ));
        assert!(fresh.snapshot().is_none(), "fresh publish never becomes ready");

        let clean_dir = stdx::test_temp::tempdir().unwrap();
        let clean_root = clean_dir.path();
        sample_workspace(clean_root);
        seed_cache(clean_root, workspace_fingerprint(clean_root));
        let clean = GraphState::for_workspace(clean_root.to_path_buf());
        refuse_install();
        let PublishAttemptOutcome::Refused(failure) = clean.try_publish_cached(clean_root, 0)
        else {
            panic!("clean adoption must preserve the final install refusal")
        };
        clean.record_load_failure(false, failure);
        assert!(clean.owes_failed());
        assert!(clean.snapshot().is_none(), "clean adoption never becomes ready");

        let stale_dir = stdx::test_temp::tempdir().unwrap();
        let stale_root = stale_dir.path();
        sample_workspace(stale_root);
        let mut stale_fingerprint = workspace_fingerprint(stale_root);
        stale_fingerprint.files = stale_fingerprint.files.wrapping_add(1);
        seed_cache(stale_root, stale_fingerprint);
        let stale = GraphState::for_workspace(stale_root.to_path_buf());
        refuse_install();
        let PublishAttemptOutcome::Refused(failure) =
            stale.try_publish_stale_and_catch_up(stale_root)
        else {
            panic!("stale adoption must preserve the final install refusal")
        };
        stale.record_load_failure(false, failure);
        assert!(stale.owes_failed());
        assert!(stale.snapshot().is_none(), "stale adoption never becomes ready");
    }

    #[cfg(not(windows))]
    #[test]
    fn incremental_publication_retries_changed_snapshot_install() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 1;\nВозврат Значение;\nКонецФункции",
        );
        super::super::snapshot::refuse_snapshot_install_for_test();

        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Refused(LoadFailure {
                reason: LoadFailureReason::TransientRefusal,
                ..
            })
        ));
        assert_eq!(
            graph.snapshot().map(|snapshot| snapshot.generation),
            None,
            "the replaced file is not served under the generation it no longer holds"
        );
    }

    /// A graph built under a lease of its own, then one module edited: what writing a point
    /// patch into the published file takes, short of the reload that would do it.
    struct PatchFixture {
        cache: crate::cache::WorkspaceCacheLayout,
        graph: GraphState,
        db: PathBuf,
        project: crate::graph::ProjectSnapshot,
        universe: crate::graph::universe::ScannedUniverse,
        patch: crate::graph_db::BodyPatch,
        meta: crate::graph_db::GraphMeta,
        plan: PatchPlan,
    }

    fn patch_fixture(root: &Path) -> PatchFixture {
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        cache.ensure().unwrap();
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache.clone())
            .with_lease(lease.clone());
        drop(build_and_publish_graph_file(root, 1, &graph, None).unwrap());
        let db = graph.graph_db_path().unwrap();
        let publication_id = graph.next_publication_id();
        let (project, universe, patch, meta, plan) =
            edit_and_compute_patch(root, &db, publication_id);
        PatchFixture { cache, graph, db, project, universe, patch, meta, plan }
    }

    /// Edit the sample module's body and work out the patch for it against the graph at `db`.
    fn edit_and_compute_patch(
        root: &Path,
        db: &Path,
        publication_id: String,
    ) -> (
        crate::graph::ProjectSnapshot,
        crate::graph::universe::ScannedUniverse,
        crate::graph_db::BodyPatch,
        crate::graph_db::GraphMeta,
        PatchPlan,
    ) {
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 1;\nВозврат Значение;\nКонецФункции",
        );
        let module = root.join("CommonModules/Сервер/Ext/Module.bsl").canonicalize().unwrap();
        let exclusions = crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &exclusions);
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let fingerprint = crate::graph::scan::fingerprint_of_project(
            &universe.stats,
            &project,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .unwrap();
        let patch = crate::graph_db::compute_body_patch(
            &project,
            &universe,
            db,
            std::slice::from_ref(&module),
            stdx::batch::BatchBudget::files(1),
        )
        .unwrap();
        let meta = crate::graph_db::GraphMeta {
            revision: 2,
            fingerprint,
            files: 0,
            built_at: "now".into(),
            publication_id,
        };
        let plan = PatchPlan {
            base: publication_base(db).unwrap(),
            target: fingerprint,
            changed: vec![module],
        };
        (project, universe, patch, meta, plan)
    }

    fn stored_revision(db: &Path) -> u64 {
        crate::graph_query::GraphDb::open(db).unwrap().freshness_token().unwrap().0
    }

    /// A point patch is written into the published file itself: the same file holds the new
    /// publication afterwards, nothing is copied or replaced, and nothing is left beside it.
    #[test]
    fn a_point_patch_is_written_into_the_published_file_and_copies_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let db = &graph_db_path(root);
        let same_file = db.with_extension("same-file");
        fs::hard_link(db, &same_file).unwrap();
        let before = fs::read(db).unwrap();
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере
Функция Считать() Экспорт
Значение = 1;
Возврат Значение;
КонецФункции",
        );

        let outcome = graph.try_incremental_reload(root, 2, 0);

        assert!(matches!(outcome, PublishAttemptOutcome::Published), "{:?}", graph.status());
        assert_eq!(stored_revision(db), 2);
        assert_ne!(
            fs::read(&same_file).unwrap(),
            before,
            "the file the graph is served from changed"
        );
        assert_eq!(fs::read(&same_file).unwrap(), fs::read(db).unwrap());
        let leftovers: Vec<_> = fs::read_dir(db.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("pending") || name.contains(".building."))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// The owner of the workspace changed before the commit: the unfinished transaction is
    /// rolled back, the file still holds the publication it held, and the refusal says why.
    #[test]
    fn lost_ownership_before_the_commit_rolls_the_patch_back() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let fixture = patch_fixture(root);
        let before = fs::read(&fixture.db).unwrap();
        let newer = crate::workspace_lease::WorkspaceLease::claim_cache(&fixture.cache);
        let super::super::snapshot::Pausing::Paused(pause) =
            fixture.graph.store.pause_for_replacement(std::time::Duration::from_secs(1))
        else {
            panic!("nothing holds the graph file");
        };

        let Err(error) = write_patch_in_place(
            &fixture.graph,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            false,
            &fixture.db,
            &fixture.plan,
            fixture.graph.observation(),
            crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST,
            pause,
            &mut None,
        ) else {
            panic!("a patch lost to a new owner was committed");
        };

        assert_eq!(error.reason, LoadFailureReason::Superseded);
        assert_eq!(publication_base(&fixture.db).unwrap(), fixture.plan.base);
        assert_eq!(stored_revision(&fixture.db), 1);
        assert_eq!(fs::read(&fixture.db).unwrap(), before, "nothing of the patch is left");
        newer.release();
    }

    #[test]
    #[cfg_attr(
        windows,
        ignore = "waits on file-change events without a bound of its own, and a run under load on Windows outlasted any limit"
    )]
    fn a_hub_event_between_post_scan_and_commit_catches_up_a_private_candidate() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let initial = hub.seq();
        let barrier_hub = hub.clone();
        let barrier_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf())
            .with_change_hub(hub.clone())
            .with_patch_precommit_hook_for_test(Arc::new(move |graph| {
                let observed = graph.observation();
                assert_eq!(
                    stored_revision(&graph.graph_db_path().unwrap()),
                    1,
                    "canonical readers keep the old publication while the candidate is prepared",
                );
                write(
                    &barrier_root,
                    "CommonModules/Сервер/Ext/Module.bsl",
                    "&НаСервере\nФункция Считать() Экспорт\nВозврат 3;\nКонецФункции",
                );
                crate::graph::test_support::wait_for_hub_seq_above(&barrier_hub, observed);
            }));
        graph.ensure_loading();
        wait_ready(&graph);
        let db = graph.graph_db_path().unwrap();
        let base = publication_base(&db).unwrap();
        let full_builds = graph.full_builds_started.load(Ordering::SeqCst);
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции",
        );
        crate::graph::test_support::wait_for_hub_seq_above(&hub, initial);

        let outcome = graph.try_incremental_reload(root, 2, hub.seq());

        match &outcome {
            PublishAttemptOutcome::Published => {}
            PublishAttemptOutcome::FallBack => {
                panic!("precommit catch-up fell back instead of publishing the proven candidate")
            }
            PublishAttemptOutcome::Refused(error) => {
                panic!("precommit catch-up was refused: {:?}: {}", error.reason, error.message)
            }
        }
        assert_ne!(publication_base(&db).unwrap().as_deref(), base.as_deref());
        assert_eq!(stored_revision(&db), 2);
        let current_project =
            crate::graph::ProjectSnapshot::load_excluding(root, &graph.cache_exclusions());
        let current = crate::graph::universe::ScannedUniverse::scan_project(&current_project);
        let current_fp = super::super::scan::fingerprint_of_project(
            &current.stats,
            &current_project,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .unwrap();
        let published = graph.snapshot().expect("the caught-up graph is published");
        assert_eq!(published.fingerprint, current_fp);
        assert_eq!(published.generation, 2);
        assert_eq!(
            lock_recover(&graph.inner).published.as_ref().unwrap().observed_through,
            Some(graph.catchup_stats_for_test().2)
        );
        let cold = root.join("cold-precommit-catchup.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&db), graph_projection(&cold));
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), full_builds);
        hub.shutdown();
    }

    #[test]
    fn a_full_candidate_catches_up_an_aba_body_edit_before_installation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let edit_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let edit_once_for_hook = edit_once.clone();
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            crate::graph::test_support::replace(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 99;\nКонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
            let before_restore = graph.observation();
            crate::graph::test_support::replace(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт КонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before_restore);
        }));
        graph.ensure_loading();
        wait_ready(&graph);

        let cold = root.join("cold-full-straddle.db");
        build_cold_graph(root, &cold);
        let db = graph.graph_db_path().unwrap();
        assert_eq!(graph_projection(&db), graph_projection(&cold));
        let (passes, _, frontier) = graph.catchup_stats_for_test();
        assert!(passes > 0, "the ABA delivery must enter candidate catch-up");
        assert!(passes <= 2, "one bounded catch-up step uses at most two passes");
        assert!(frontier > 0, "the caught-up publication records the delivered frontier");
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
        hub.shutdown();
    }

    #[test]
    fn a_full_candidate_publishes_the_fingerprint_after_catch_up() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let edit_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let edit_once_for_hook = edit_once.clone();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            write(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 99;\nКонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
        }));
        graph.ensure_loading();
        wait_ready(&graph);

        let project =
            crate::graph::ProjectSnapshot::load_excluding(root, &graph.cache_exclusions());
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let expected = super::super::scan::fingerprint_of_project(
            &universe.stats,
            &project,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .expect("the final source tree has a complete fingerprint");
        let published = graph.snapshot().expect("the caught-up candidate is published");
        assert_eq!(published.fingerprint, expected);
        assert!(!published.force_stale);
        assert_eq!(
            lock_recover(&graph.inner).published.as_ref().unwrap().observed_through,
            Some(graph.catchup_stats_for_test().2)
        );
        let cold = root.join("cold-full-catchup-final-fingerprint.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&graph.graph_db_path().unwrap()), graph_projection(&cold));
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
        hub.shutdown();
    }

    /// The callers of a form module are found only by a full build. A new exported method
    /// landing there while a patch is prepared must not leave a candidate that no resume can
    /// finish.
    #[test]
    fn a_patch_catch_up_that_needs_a_full_build_drops_its_candidate() {
        const FORM: &str = "CommonForms/Форма/Ext/Form/Module.bsl";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(root, FORM, "Процедура Первая() Экспорт\nКонецПроцедуры");
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf())
            .with_change_hub(hub.clone())
            .with_patch_precommit_hook_for_test(Arc::new(move |graph| {
                let before = graph.observation();
                write(
                    &hook_root,
                    FORM,
                    "Процедура Первая() Экспорт\nКонецПроцедуры\nПроцедура Вторая() Экспорт\nКонецПроцедуры",
                );
                crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
            }));
        graph.ensure_loading();
        wait_ready(&graph);
        let before = hub.seq();
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции",
        );
        crate::graph::test_support::wait_for_hub_seq_above(&hub, before);

        match graph.try_incremental_reload(root, 2, hub.seq()) {
            PublishAttemptOutcome::Refused(failure) => {
                assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
                assert!(
                    !failure.message.contains("catch-up remains pending"),
                    "a discarded candidate must not report pending catch-up: {}",
                    failure.message,
                );
            }
            _ => panic!("the patch straddled the form edit and cannot publish"),
        }
        let candidate = graph.cache().unwrap().graph_candidate_path();
        assert!(!candidate.exists(), "a discarded private candidate must not remain on disk");
        assert!(
            !candidate_marker_path(&candidate).exists(),
            "a discarded candidate marker must not remain on disk",
        );
        assert_the_next_build_publishes(root, &graph);
        hub.shutdown();
    }

    /// Dropping a non-resumable private candidate must also remove its on-disk files so an
    /// in-place patch advancing `publication_id` does not make the next private candidate see
    /// its own stale file as an unrelated replacement.
    #[test]
    fn a_discarded_patch_candidate_does_not_block_later_private_patches() {
        const FORM: &str = "CommonForms/Форма/Ext/Form/Module.bsl";
        const SERVER: &str = "CommonModules/Сервер/Ext/Module.bsl";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(root, FORM, "Процедура Первая() Экспорт\nКонецПроцедуры");
        let hub = crate::graph::test_support::manual_workspace_hub(root);
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf())
            .with_change_hub(hub.clone())
            .with_patch_precommit_hook_for_test(Arc::new(move |_| {
                write(
                    &hook_root,
                    FORM,
                    "Процедура Первая() Экспорт\nКонецПроцедуры\nПроцедура Вторая() Экспорт\nКонецПроцедуры",
                );
                hook_hub.deliver_modified_for_test(&hook_root.join(FORM));
            }));
        graph.ensure_loading();
        wait_ready(&graph);

        write(root, SERVER, "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции");
        hub.deliver_modified_for_test(&root.join(SERVER));
        match graph.try_incremental_reload(root, 2, hub.seq()) {
            PublishAttemptOutcome::Refused(failure) => {
                assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
            }
            _ => panic!("the patch straddled the form edit and cannot publish"),
        }

        // Revert the form edit so the remaining body edit publishes in place and advances
        // publication_id without touching the candidate path.
        write(root, FORM, "Процедура Первая() Экспорт\nКонецПроцедуры");
        hub.deliver_modified_for_test(&root.join(FORM));
        graph.run_load(true);
        assert_eq!(stored_revision(&graph_db_path(root)), 2);

        // The next edit takes the private-candidate path over the new publication_id.
        write(root, SERVER, "&НаСервере\nФункция Считать() Экспорт\nВозврат 3;\nКонецФункции");
        hub.deliver_modified_for_test(&root.join(SERVER));
        graph.inject_next_patch_budget_for_test();
        match graph.try_incremental_reload(root, 3, hub.seq()) {
            PublishAttemptOutcome::Published => {}
            PublishAttemptOutcome::Refused(error) => {
                panic!("later private patch failed: {:?}: {}", error.reason, error.message);
            }
            PublishAttemptOutcome::FallBack => {
                panic!("later private patch unexpectedly fell back to full build");
            }
        }
        assert_eq!(stored_revision(&graph_db_path(root)), 3);
        hub.shutdown();
    }

    #[test]
    fn a_budget_straddled_patch_keeps_its_resumable_candidate_for_the_next_load() {
        const SERVER: &str = "CommonModules/Сервер/Ext/Module.bsl";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::manual_workspace_hub(root);
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf())
            .with_change_hub(hub.clone())
            .with_patch_precommit_hook_for_test(Arc::new(move |_| {
                write(
                    &hook_root,
                    SERVER,
                    "&НаСервере\nФункция Считать() Экспорт\nВозврат 3;\nКонецФункции",
                );
                hook_hub.deliver_modified_for_test(&hook_root.join(SERVER));
            }));
        graph.ensure_loading();
        wait_ready(&graph);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);

        write(root, SERVER, "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции");
        hub.deliver_modified_for_test(&root.join(SERVER));
        graph.inject_next_patch_budget_for_test();
        graph.yield_next_catchup_step_for_test();
        match graph.try_incremental_reload(root, 2, hub.seq()) {
            PublishAttemptOutcome::Refused(failure) => {
                assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
            }
            _ => panic!("the yielded catch-up must keep its private candidate pending"),
        }
        let candidate = graph.cache().unwrap().graph_candidate_path();
        assert!(lock_recover(&graph.pending_candidate).is_some());
        assert!(candidate.exists(), "a resumable private candidate must remain on disk");

        graph.run_load(true);
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
        assert_eq!(stored_revision(&graph_db_path(root)), 2);
        hub.shutdown();
    }

    #[test]
    fn a_stale_candidate_from_an_earlier_publication_is_replaced_by_a_private_patch() {
        const SERVER: &str = "CommonModules/Сервер/Ext/Module.bsl";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::manual_workspace_hub(root);
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.ensure_loading();
        wait_ready(&graph);

        let db = graph_db_path(root);
        let candidate = graph.cache().unwrap().graph_candidate_path();
        fs::copy(&db, &candidate).unwrap();
        let format = crate::graph_db::SCHEMA_VERSION;
        fs::write(
            candidate_marker_path(&candidate),
            format!(r#"{{"format":{format},"base":"earlier-publication","complete":false}}"#),
        )
        .unwrap();

        write(root, SERVER, "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции");
        hub.deliver_modified_for_test(&root.join(SERVER));
        graph.inject_next_patch_budget_for_test();
        match graph.try_incremental_reload(root, 2, hub.seq()) {
            PublishAttemptOutcome::Published => {}
            PublishAttemptOutcome::Refused(error) => {
                panic!(
                    "private patch failed over stale candidate: {:?}: {}",
                    error.reason, error.message
                );
            }
            PublishAttemptOutcome::FallBack => {
                panic!("private patch unexpectedly fell back to full build");
            }
        }
        assert_eq!(stored_revision(&db), 2);
        hub.shutdown();
    }

    #[test]
    fn resume_keeps_a_newer_schema_candidate_intact_on_error() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::manual_workspace_hub(root);
        let edit_once = std::sync::atomic::AtomicBool::new(false);
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.yield_next_catchup_step_for_test();
        graph.set_build_candidate_hook_for_test(Arc::new(move |_| {
            if edit_once.swap(true, Ordering::SeqCst) {
                return;
            }
            let rel = "CommonModules/Сервер/Ext/Module.bsl";
            write(
                &hook_root,
                rel,
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 7;\nКонецФункции",
            );
            hook_hub.deliver_modified_for_test(&hook_root.join(rel));
        }));

        assert!(build_and_publish_graph_file(root, 1, &graph, None).is_err());
        let candidate = graph.cache().unwrap().graph_candidate_path();
        Connection::open(&candidate)
            .unwrap()
            .execute(
                "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
                [(crate::graph_db::SCHEMA_VERSION + 1).to_string()],
            )
            .unwrap();
        let before = fs::read(&candidate).unwrap();
        let project =
            crate::graph::ProjectSnapshot::load_excluding(root, &graph.cache_exclusions());
        hub.degrade_external();
        assert!(resume_pending_full_candidate(root, &graph, &project, 2, None).unwrap().is_none());
        assert_eq!(
            fs::read(&candidate).unwrap(),
            before,
            "a newer-schema candidate must remain untouched when resume declines early",
        );
        hub.shutdown();
    }

    #[test]
    fn a_full_catch_up_that_needs_a_full_build_drops_its_candidate() {
        const FORM: &str = "CommonForms/Форма/Ext/Form/Module.bsl";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(root, FORM, "Процедура Первая() Экспорт\nКонецПроцедуры");
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let edit_once = std::sync::atomic::AtomicBool::new(false);
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            write(
                &hook_root,
                FORM,
                "Процедура Первая() Экспорт\nКонецПроцедуры\nПроцедура Вторая() Экспорт\nКонецПроцедуры",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
        }));

        let failure = match build_and_publish_graph_file(root, 1, &graph, None) {
            Ok(_) => panic!("the build straddled the form edit and cannot publish"),
            Err(failure) => failure,
        };
        assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
        assert_the_next_build_publishes(root, &graph);
        hub.shutdown();
    }

    /// A file nobody can read may stay so for good. A full build publishes over it, so a
    /// catch-up that met one must not hold the graph back until it opens.
    #[cfg(unix)]
    #[test]
    fn a_full_catch_up_over_an_unreadable_file_drops_its_candidate() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_common_module(root, "Закрытый", true, "Процедура Скрытая() Экспорт\nКонецПроцедуры");
        let closed = root.join("CommonModules/Закрытый/Ext/Module.bsl");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&closed).is_ok() {
            // Permissions do not bind this user (UID 0): the input cannot exist.
            return;
        }
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let edit_once = std::sync::atomic::AtomicBool::new(false);
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            // One event: a second one landing in the next build would straddle it as well.
            crate::graph::test_support::replace(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 2;\nКонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
        }));

        let failure = match build_and_publish_graph_file(root, 1, &graph, None) {
            Ok(_) => panic!("the build straddled the edit and cannot publish"),
            Err(failure) => failure,
        };
        assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
        assert_the_next_build_publishes(root, &graph);
        assert_eq!(meta_string(&graph_db_path(root), "force_stale"), "1");
        hub.shutdown();
    }

    #[track_caller]
    fn assert_the_next_build_publishes(root: &Path, graph: &GraphState) {
        assert!(
            lock_recover(&graph.pending_candidate).is_none(),
            "a candidate only a full build can replace was kept for resuming",
        );
        if let Err(failure) = build_and_publish_graph_file(root, 3, graph, None) {
            panic!("the next build was refused: {:?}: {}", failure.reason, failure.message);
        }
        let cold = root.join("cold-after-dropped-candidate.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&graph.graph_db_path().unwrap()), graph_projection(&cold));
    }

    #[test]
    fn an_incomplete_full_candidate_resumes_its_catchup_without_a_second_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let edit_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let edit_once_for_hook = edit_once.clone();
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.yield_next_catchup_step_for_test();
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            write(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 7;\nКонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
        }));

        let failure = match build_and_publish_graph_file(root, 1, &graph, None) {
            Ok(_) => panic!("the deterministic step boundary must leave a pending candidate"),
            Err(error) => error,
        };
        assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
        assert!(lock_recover(&graph.pending_candidate).is_some());
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);

        let project =
            crate::graph::ProjectSnapshot::load_excluding(root, &graph.cache_exclusions());
        let candidate = graph.cache().unwrap().graph_candidate_path();
        let passes_before_expired_step = graph.catchup_stats_for_test().0;
        {
            let mut pending = lock_recover(&graph.pending_candidate);
            let pending = pending.as_mut().unwrap();
            assert!(catch_up_straddled_candidate(
                root,
                &graph,
                &candidate,
                &project,
                2,
                None,
                pending,
                std::time::Instant::now() - std::time::Duration::from_millis(1),
            )
            .unwrap()
            .is_none());
        }
        assert_eq!(graph.catchup_stats_for_test().0, passes_before_expired_step);
        let resumed = resume_pending_full_candidate(root, &graph, &project, 2, None)
            .unwrap()
            .expect("the pending candidate resumes with its final stamp");
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        assert_eq!(
            resumed.0,
            super::super::scan::fingerprint_of_project(
                &universe.stats,
                &project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint()
            )
            .unwrap()
        );
        assert_eq!(resumed.1, graph.catchup_stats_for_test().2);
        assert!(lock_recover(&graph.pending_candidate).is_none());
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 1);
        assert_eq!(graph.catchup_stats_for_test().1, 1, "one retained candidate was resumed");

        let cold = root.join("cold-resumed-candidate.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&candidate), graph_projection(&cold));
        assert!(matches!(
            inspect_candidate(
                &candidate,
                None,
                super::super::scan::fingerprint_of_project(
                    &crate::graph::universe::ScannedUniverse::scan_project(&project).stats,
                    &project,
                    bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
                )
                .unwrap(),
                true,
            ),
            CandidateState::Reusable { revision: 2, .. }
        ));
        hub.shutdown();
    }

    #[test]
    fn budget_exhaustion_without_committed_progress_drops_resumable_to_avoid_infinite_retry() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let hub = crate::graph::test_support::workspace_hub(root);
        assert!(hub.wait_until_watching());
        let edit_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let edit_once_for_hook = edit_once.clone();
        let hook_hub = hub.clone();
        let hook_root = root.to_path_buf();
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.yield_next_catchup_step_for_test();
        graph.set_build_candidate_hook_for_test(Arc::new(move |graph| {
            if edit_once_for_hook.swap(true, Ordering::SeqCst) {
                return;
            }
            let before = graph.observation();
            write(
                &hook_root,
                "CommonModules/Сервер/Ext/Module.bsl",
                "&НаСервере\nФункция Считать() Экспорт\nВозврат 7;\nКонецФункции",
            );
            crate::graph::test_support::wait_for_hub_seq_above(&hook_hub, before);
        }));
        assert!(build_and_publish_graph_file(root, 1, &graph, None).is_err());
        assert!(lock_recover(&graph.pending_candidate).is_some());

        // Edit again so the next catch-up pass has real work, then give a budget too short
        // to complete that pass — simulating a 16k-module config exceeding 60s on a single pass.
        let before = graph.observation();
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nВозврат 9;\nКонецФункции",
        );
        crate::graph::test_support::wait_for_hub_seq_above(&hub, before);

        let project =
            crate::graph::ProjectSnapshot::load_excluding(root, &graph.cache_exclusions());
        let candidate = graph.cache().unwrap().graph_candidate_path();
        graph.inject_next_patch_budget_for_test();
        {
            let mut pending_guard = lock_recover(&graph.pending_candidate);
            let pending = pending_guard.as_mut().unwrap();
            let result = catch_up_straddled_candidate(
                root,
                &graph,
                &candidate,
                &project,
                2,
                None,
                pending,
                std::time::Instant::now() + INCREMENTAL_CANDIDATE_BUDGET,
            );
            assert!(
                result.is_err(),
                "injected budget exhaustion inside pass 0 must fail catch-up: {result:?}"
            );
            assert!(
                !pending.resumable,
                "zero-progress budget exhaustion must clear resumable so next reload falls back",
            );
        }
        assert!(resume_pending_full_candidate(root, &graph, &project, 2, None).unwrap().is_none());
        assert!(lock_recover(&graph.pending_candidate).is_none());
        build_and_publish_graph_file(root, 2, &graph, None)
            .expect("normal build succeeds after non-advancing pending candidate is discarded");
        let cold = root.join("cold-after-budget-drop.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&graph.graph_db_path().unwrap()), graph_projection(&cold));
        hub.shutdown();
    }

    /// SQL that outlasts its budget is interrupted and rolled back, and the same plan doing it
    /// twice is not tried a third time.
    #[test]
    fn a_patch_that_outlasts_its_budget_is_rolled_back_and_the_repeat_is_counted() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let fixture = patch_fixture(root);

        let refused = crate::graph_db::begin_body_patch(
            &fixture.db,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            false,
            std::time::Duration::ZERO,
        );

        assert!(matches!(refused, Err(crate::graph_db::PatchError::Budget)));
        drop(refused);
        assert_eq!(publication_base(&fixture.db).unwrap(), fixture.plan.base);
        assert_eq!(stored_revision(&fixture.db), 1);
        assert_eq!(fixture.graph.note_patch_overrun(&fixture.plan), 1);
        assert_eq!(fixture.graph.note_patch_overrun(&fixture.plan), 2);
        let other = PatchPlan { base: Some("elsewhere-1".into()), ..fixture.plan.clone() };
        assert_eq!(fixture.graph.note_patch_overrun(&other), 1, "another base starts again");
    }

    #[test]
    fn a_budgeted_patch_is_applied_to_a_private_backup_without_a_full_build() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let fixture = patch_fixture(dir.path());
        let full_builds = fixture.graph.full_builds_started.load(Ordering::SeqCst);
        let super::super::snapshot::Pausing::Paused(pause) =
            fixture.graph.store.pause_for_replacement(std::time::Duration::from_secs(1))
        else {
            panic!("the published graph is readable before the patch");
        };

        let application = write_patch_in_place(
            &fixture.graph,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            false,
            &fixture.db,
            &fixture.plan,
            fixture.graph.observation(),
            std::time::Duration::ZERO,
            pause,
            &mut None,
        )
        .expect("a budget timeout continues on the private backup");

        assert_eq!(application.modules, fixture.patch.modules());
        assert_eq!(application.fingerprint, fixture.plan.target);
        assert_eq!(
            publication_base(&fixture.db).unwrap(),
            Some(fixture.meta.publication_id.clone())
        );
        assert_eq!(stored_revision(&fixture.db), fixture.meta.revision);
        assert_eq!(
            fixture.graph.full_builds_started.load(Ordering::SeqCst),
            full_builds,
            "a SQL budget does not start a full projection",
        );
        let candidate = fixture.cache.graph_candidate_path();
        assert!(!candidate.exists());
        drop(application.pause);
    }

    #[test]
    fn a_full_sqlite_candidate_preserves_the_good_publication_and_operation_error() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let fixture = patch_fixture(dir.path());
        let base = publication_base(&fixture.db).unwrap();
        let before = fs::read(&fixture.db).unwrap();
        fixture.graph.set_backup_destination_hook_for_test(Arc::new(|connection| {
            connection.pragma_update(None, "max_page_count", 1).unwrap();
        }));

        let result = apply_patch_candidate(
            &fixture.graph,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            &fixture.db,
            &fixture.plan,
            BuildCoherence { cursor: None, cutoff: fixture.graph.observation() },
        );

        let error = match result {
            Ok(_) => panic!("the one-page destination must reject the online backup"),
            Err(error) => error,
        };
        assert_eq!(error.reason, LoadFailureReason::OperationError);
        assert_eq!(publication_base(&fixture.db).unwrap(), base);
        assert_eq!(stored_revision(&fixture.db), 1);
        assert_eq!(fs::read(&fixture.db).unwrap(), before, "the old canonical bytes remain good");
        let candidate = fixture.cache.graph_candidate_path();
        assert!(candidate.exists(), "the failed private candidate is retained for owner cleanup");
        let marker: CandidateMarker =
            serde_json::from_slice(&fs::read(candidate_marker_path(&candidate)).unwrap()).unwrap();
        assert!(!marker.complete, "a partial backup is never adoptable");
    }

    #[test]
    fn an_expired_incremental_candidate_deadline_keeps_the_backup_private() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let fixture = patch_fixture(dir.path());
        let base = publication_base(&fixture.db).unwrap();
        let before = fs::read(&fixture.db).unwrap();
        let before_projection = graph_projection(&fixture.db);
        let full_builds = fixture.graph.full_builds_started.load(Ordering::SeqCst);

        let mut discarded = false;
        let result = apply_patch_candidate_inner(
            &fixture.graph,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            &fixture.db,
            &fixture.plan,
            BuildCoherence { cursor: None, cutoff: fixture.graph.observation() },
            std::time::Instant::now() - std::time::Duration::from_millis(1),
            &mut discarded,
        );
        assert!(!discarded, "an expired backup keeps the candidate pending rather than discarded");

        let error = match result {
            Ok(_) => panic!("an expired deadline must refuse the private candidate"),
            Err(error) => error,
        };
        assert_eq!(error.reason, LoadFailureReason::TransientRefusal, "{error}");
        assert!(error.message.contains("deadline during backup"), "{error}");
        assert_eq!(publication_base(&fixture.db).unwrap(), base);
        assert_eq!(stored_revision(&fixture.db), 1);
        assert_eq!(fs::read(&fixture.db).unwrap(), before, "canonical database stays unchanged");
        assert_eq!(graph_projection(&fixture.db), before_projection);
        assert_eq!(
            fixture.graph.full_builds_started.load(Ordering::SeqCst),
            full_builds,
            "a spent candidate budget does not start a full projection",
        );

        let candidate = fixture.cache.graph_candidate_path();
        assert!(candidate.exists(), "the interrupted backup remains private for owner cleanup");
        let marker: CandidateMarker =
            serde_json::from_slice(&fs::read(candidate_marker_path(&candidate)).unwrap()).unwrap();
        assert!(!marker.complete, "a timed-out backup cannot be installed or adopted");
    }

    /// Another process holding the file's write lock is waited for briefly, and then the patch
    /// is refused for a later attempt with nothing written.
    #[test]
    fn a_patch_does_not_wait_long_for_another_writer() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let fixture = patch_fixture(root);
        let other = rusqlite::Connection::open(&fixture.db).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();

        let refused = crate::graph_db::begin_body_patch(
            &fixture.db,
            &fixture.project,
            &fixture.universe,
            &fixture.patch,
            &fixture.meta,
            false,
            crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST,
        );

        assert!(matches!(refused, Err(crate::graph_db::PatchError::Busy)));
        if cfg!(timing_contract) {
            assert!(started.elapsed() < std::time::Duration::from_secs(3));
        }
        other.execute_batch("ROLLBACK").unwrap();
        assert_eq!(stored_revision(&fixture.db), 1);
    }

    /// What a child process of a crash test does: build the sample graph in the workspace it is
    /// given, then take the step the test names, announce it, and wait to be killed.
    fn patch_child_workspace(step: &str) -> Option<PathBuf> {
        std::env::var_os(format!("BSL_PATCH_CHILD_{step}")).map(PathBuf::from)
    }

    fn announce_and_wait(announcement: &str) {
        println!("READY {announcement}");
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }

    /// Run `test` again as a child in `root` for `step`, and return it once it has announced,
    /// with what it announced.
    fn spawn_patch_child(test: &str, step: &str, root: &Path) -> (PatchChild, String) {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--test-threads", "1"])
            .env(format!("BSL_PATCH_CHILD_{step}"), root)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
        let child = PatchChild(child);
        let (announced_tx, announced_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match std::io::BufRead::read_line(&mut reader, &mut line) {
                    Ok(0) => {
                        let _ = announced_tx.send(Err("the child ended before announcing"));
                        return;
                    }
                    Ok(_) => {
                        // The harness's own "test ... " prefix is on the same line.
                        if let Some((_, announcement)) = line.split_once("READY ") {
                            let _ = announced_tx.send(Ok(announcement.trim().to_owned()));
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = announced_tx.send(Err("could not read the child's announcement"));
                        tracing::debug!(%error, "patch child announcement read failed");
                        return;
                    }
                }
            }
        });
        let announcement = announced_rx
            .recv_timeout(test_utils::wait::hang_guard(Duration::from_secs(60)))
            .expect("the child did not announce before the hang guard expired")
            .unwrap_or_else(|message| panic!("{message}"));
        (child, announcement)
    }

    fn kill(mut child: PatchChild) {
        child.0.kill().unwrap();
    }

    /// A child of a crash test, ended and reaped however the test that started it ends.
    struct PatchChild(std::process::Child);

    impl Drop for PatchChild {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A process that dies with the patch written and not committed leaves the file to be
    /// opened as it was: the next open finishes what the interrupted writer left, the old
    /// publication is in place, and the same patch then applies once.
    #[test]
    fn a_crash_before_the_commit_leaves_the_old_publication_and_the_patch_applies_once() {
        const TEST: &str = "graph::build::tests::a_crash_before_the_commit_leaves_the_old_publication_and_the_patch_applies_once";
        if let Some(root) = patch_child_workspace("BEFORE") {
            let fixture = patch_fixture(&root);
            let Ok(_open) = crate::graph_db::begin_body_patch(
                &fixture.db,
                &fixture.project,
                &fixture.universe,
                &fixture.patch,
                &fixture.meta,
                false,
                crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST,
            ) else {
                panic!("the child could not write the patch");
            };
            announce_and_wait(&fixture.db.display().to_string());
            return;
        }
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let (child, db) = spawn_patch_child(TEST, "BEFORE", root);
        let db = PathBuf::from(db);
        kill(child);

        super::super::snapshot::recover_hot_journal(&db).unwrap();
        assert_eq!(stored_revision(&db), 1, "the old publication is in place");
        assert!(crate::graph_query::GraphDb::open(&db).unwrap().quick_check().is_ok());

        let (project, universe, patch, meta, _) =
            edit_and_compute_patch(root, &db, "after-crash-1".into());
        let Ok(open) = crate::graph_db::begin_body_patch(
            &db,
            &project,
            &universe,
            &patch,
            &meta,
            false,
            crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST,
        ) else {
            panic!("the patch cannot be written after the crash");
        };
        open.commit().unwrap();
        assert_eq!(stored_revision(&db), 2);
        assert_eq!(publication_base(&db).unwrap().as_deref(), Some("after-crash-1"));
    }

    /// A process that dies with the interrupted write already spilled to the file — the journal
    /// is what holds the old pages — is recovered by the next open, without the journal being
    /// deleted by hand, and the file is the one it was before.
    #[test]
    fn a_hot_journal_is_recovered_by_the_next_open_and_the_file_is_as_it_was() {
        const TEST: &str = "graph::build::tests::a_hot_journal_is_recovered_by_the_next_open_and_the_file_is_as_it_was";
        if let Some(root) = patch_child_workspace("SPILL") {
            let fixture = patch_fixture(&root);
            let length = fs::metadata(&fixture.db).unwrap().len();
            let conn = rusqlite::Connection::open(&fixture.db).unwrap();
            conn.query_row("PRAGMA journal_mode = PERSIST", [], |r| r.get::<_, String>(0)).unwrap();
            conn.execute_batch("PRAGMA cache_size = 10; BEGIN IMMEDIATE;").unwrap();
            conn.execute_batch(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000)
                 INSERT INTO meta (key, value) SELECT 'junk' || x, randomblob(1000) FROM c;",
            )
            .unwrap();
            announce_and_wait(&format!("{length} {}", fixture.db.display()));
            return;
        }
        let dir = stdx::test_temp::tempdir().unwrap();
        let (child, announced) = spawn_patch_child(TEST, "SPILL", dir.path());
        let (length, db) = announced.split_once(' ').unwrap();
        let (length, db) = (length.parse::<u64>().unwrap(), PathBuf::from(db));
        kill(child);

        let mut journal = db.as_os_str().to_owned();
        journal.push("-journal");
        assert!(
            fs::metadata(Path::new(&journal)).is_ok_and(|journal| journal.len() > 0),
            "the crash left a journal to recover"
        );
        assert!(
            fs::metadata(&db).unwrap().len() > length,
            "the interrupted write reached the file"
        );

        super::super::snapshot::recover_hot_journal(&db).unwrap();

        assert_eq!(fs::metadata(&db).unwrap().len(), length, "the file is as long as it was");
        assert_eq!(stored_revision(&db), 1);
        let conn = rusqlite::Connection::open(&db).unwrap();
        let junk: i64 = conn
            .query_row("SELECT COUNT(*) FROM meta WHERE key LIKE 'junk%'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(junk, 0, "nothing of the interrupted write is left");
        assert!(crate::graph_query::GraphDb::open(&db).unwrap().quick_check().is_ok());
    }

    /// The boot recovers a journal an interrupted patch left before it inspects the cached
    /// graph: the cache is served at once instead of looking unreadable.
    #[test]
    fn the_boot_recovers_a_hot_journal_before_serving_the_cache() {
        const TEST: &str =
            "graph::build::tests::the_boot_recovers_a_hot_journal_before_serving_the_cache";
        if let Some(root) = patch_child_workspace("BOOT") {
            let fixture = patch_fixture(&root);
            let conn = rusqlite::Connection::open(&fixture.db).unwrap();
            conn.query_row("PRAGMA journal_mode = PERSIST", [], |r| r.get::<_, String>(0)).unwrap();
            conn.execute_batch("PRAGMA cache_size = 10; BEGIN IMMEDIATE;").unwrap();
            conn.execute_batch(
                "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 20000)
                 INSERT INTO meta (key, value) SELECT 'junk' || x, randomblob(1000) FROM c;",
            )
            .unwrap();
            announce_and_wait(&fixture.db.display().to_string());
            return;
        }
        let dir = stdx::test_temp::tempdir().unwrap();
        let (child, db) = spawn_patch_child(TEST, "BOOT", dir.path());
        kill(child);
        let mut journal = PathBuf::from(&db).into_os_string();
        journal.push("-journal");
        assert!(
            fs::metadata(Path::new(&journal)).is_ok_and(|journal| journal.len() > 0),
            "the crash left a journal to recover"
        );

        let root = dir.path();
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        let mut engine = bsl_search::SearchEngine::fts_only(&cache.search_db_path()).unwrap();
        graph.start_workspace_graph(&mut engine, root);

        assert!(
            matches!(graph.status(), GraphStatus::Ready { .. }),
            "the cached graph is served by the boot itself: {:?}",
            graph.status()
        );
        assert_eq!(graph.full_builds_started.load(Ordering::SeqCst), 0, "nothing was rebuilt");
        // The catch-up the stale cache owes runs on; it ends before the workspace goes away.
        wait_until(&graph, "the catch-up to finish", || !graph.build_in_flight());
        wait_ready(&graph);
    }

    /// A process that dies after the commit leaves the new publication whole: nothing is rolled
    /// back, nothing is applied twice, and the file opens without recovery.
    #[test]
    fn a_crash_after_the_commit_leaves_the_new_publication() {
        const TEST: &str =
            "graph::build::tests::a_crash_after_the_commit_leaves_the_new_publication";
        if let Some(root) = patch_child_workspace("AFTER") {
            let fixture = patch_fixture(&root);
            let Ok(open) = crate::graph_db::begin_body_patch(
                &fixture.db,
                &fixture.project,
                &fixture.universe,
                &fixture.patch,
                &fixture.meta,
                false,
                crate::graph_db::PATCH_SQL_BUDGET_NOT_UNDER_TEST,
            ) else {
                panic!("the child could not write the patch");
            };
            open.commit().unwrap();
            announce_and_wait(&format!("{} {}", fixture.meta.publication_id, fixture.db.display()));
            return;
        }
        let dir = stdx::test_temp::tempdir().unwrap();
        let (child, announced) = spawn_patch_child(TEST, "AFTER", dir.path());
        let (publication, db) = announced.split_once(' ').unwrap();
        let (publication, db) = (publication.to_owned(), PathBuf::from(db));
        kill(child);

        super::super::snapshot::recover_hot_journal(&db).unwrap();

        assert_eq!(stored_revision(&db), 2);
        assert_eq!(publication_base(&db).unwrap(), Some(publication));
        let graph = crate::graph_query::GraphDb::open(&db).unwrap();
        assert!(graph.quick_check().is_ok());
        assert!(!graph.freshness_token().unwrap().2, "the final force_stale was committed with it");
    }

    /// The search context is refreshed once the patch is committed and installed, against the
    /// patch's own publication, and a body-only patch does not ask for the whole collection to be
    /// rendered again.
    #[test]
    fn a_point_patch_refreshes_the_search_context_against_its_own_publication() {
        use super::super::test_support::{wait_publish_pass_within, WAIT_CEILING};

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let signals = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook = {
            let signals = std::sync::Arc::clone(&signals);
            std::sync::Arc::new(move |signal: crate::graph::GraphPublishSignal| {
                signals.lock().unwrap().push((signal.revision, signal.topology_changed));
                crate::graph::GraphPublishOutcome::HANDLED
            })
                as std::sync::Arc<
                    dyn Fn(crate::graph::GraphPublishSignal) -> crate::graph::GraphPublishOutcome
                        + Send
                        + Sync,
                >
        };
        let graph = GraphState::for_workspace(root.to_path_buf()).with_publish_hook(hook);
        graph.ensure_loading();
        wait_ready(&graph);
        wait_publish_pass_within(&graph, WAIT_CEILING, 1);
        signals.lock().unwrap().clear();
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 1;\nВозврат Значение;\nКонецФункции",
        );

        let outcome = graph.try_incremental_reload(root, 2, 0);

        assert!(matches!(outcome, PublishAttemptOutcome::Published));
        assert_eq!(
            *signals.lock().unwrap(),
            vec![(2, false)],
            "one refresh, for the patch's revision, without a whole-collection request"
        );
        assert_eq!(stored_revision(&graph_db_path(root)), 2);
    }

    #[test]
    fn invalid_cached_graph_falls_back_without_rearming_ownership_retry() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let path = graph_db_path(root);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"not sqlite").unwrap();

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.run_load(false);

        assert!(matches!(graph.status(), GraphStatus::Ready { .. }));
        assert!(!graph.owes_failed());
        assert!(graph.snapshot().is_some(), "the invalid cache fell back to a real build");
    }

    #[test]
    fn full_reload_changed_install_serves_no_stale_generation_and_retries() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        write(root, "CommonModules/Сервер.xml", "<MetaDataObject><changed/></MetaDataObject>");
        super::super::snapshot::refuse_snapshot_install_for_test();

        graph.run_load(true);

        assert_eq!(
            graph.snapshot().map(|snapshot| snapshot.generation),
            None,
            "the replaced file is not served under the generation it no longer holds"
        );
        assert!(graph.owes_failed());
        assert!(matches!(
            lock_recover(&graph.inner).published.as_ref().unwrap().reload,
            ReloadState::Failed(_)
        ));
    }

    /// A reload of a ready graph that failed is still owed: the graph says it is behind, a
    /// nudge inside the failure's backoff starts nothing, and the watcher's alarm is armed for
    /// when the backoff runs out.
    #[test]
    fn a_failed_reload_is_owed_behind_its_backoff() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        // Keep a hub for the graph's observation boundary, but record this test's fact
        // directly: this test measures failed-reload backoff, not filesystem delivery.
        let hub = crate::graph::test_support::workspace_hub(root);
        let graph = GraphState::for_workspace(root.to_path_buf()).with_change_hub(hub.clone());
        graph.set_watch(super::super::watcher::WatchPhase::Running, None);
        graph.ensure_loading();
        wait_ready(&graph);
        assert_eq!(published_report(&graph).stale, Some(false));
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "Функция Считать() Экспорт Возврат 2; КонецФункции",
        );
        graph.record_change_quietly(graph.observation().saturating_add(1));
        let refused =
            || LoadFailure::new(LoadFailureReason::TransientRefusal, "the lease was busy");
        // The second refusal in a row is the one with a real delay.
        graph.record_load_failure(true, refused());
        graph.record_load_failure(true, refused());

        assert_eq!(
            published_report(&graph).stale,
            Some(true),
            "a graph whose reload failed read fresh"
        );
        graph.nudge_rebuild();
        assert!(
            graph.owes_change().is_some(),
            "the backoff was stepped around instead of keeping the change owed",
        );
        assert!(matches!(
            lock_recover(&graph.inner).published.as_ref().unwrap().reload,
            ReloadState::Failed(_)
        ));
        let now = std::time::Instant::now();
        let due = graph.wake_at(now).expect("nobody owns the failed reload");
        assert!(
            due > now + std::time::Duration::from_secs(10),
            "the retry is not held off: {:?}",
            due - now
        );
    }

    /// A retry the owner could not start — its lease could not be confirmed just then — keeps
    /// the failed reload owed: the graph still reads behind and the alarm stays armed.
    #[test]
    fn a_failed_reload_whose_retry_is_held_stays_owed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache_without_heartbeat(
            &crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        // Two clocks: the graph's policy stays at t0 for the whole stand, while the lease's own
        // lock wait plays its budget out on another.
        let clock = Arc::new(crate::test_clock::TestClock::default());
        let _virtual = crate::workspace_lease::VirtualLockWait::install(Arc::new(
            crate::test_clock::TestClock::default(),
        ));
        let graph = GraphState::for_workspace(root.to_path_buf())
            .with_lease(lease.clone())
            .with_clock(Arc::clone(&clock))
            .with_manual_builds();
        graph.ensure_loading();
        let built = graph.run_next_build();
        assert!(matches!(built.status, GraphStatus::Ready { .. }), "{built:?}");
        assert_eq!(graph.queued_builds(), 0);
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "Функция Считать() Экспорт Возврат 3; КонецФункции",
        );
        graph.record_load_failure(true, LoadFailure::refused("the lease was busy"));
        // The record gone and its lock held elsewhere: the lease cannot be confirmed for now,
        // which is not a takeover.
        std::fs::remove_file(crate::cache::WorkspaceCacheLayout::for_workspace(root).lease_path())
            .unwrap();
        let held = lease.hold_file_lock_once_for_test();
        graph.drive();
        assert!(!lease.is_superseded(), "the probe took the workspace over");
        assert_eq!(graph.queued_builds(), 0, "a retry the lease could not confirm was started");
        assert!(graph.owes_failed(), "the held retry dropped the debt");
        let wake = graph.wake_at(graph.now()).expect("the held retry dropped its alarm");
        assert_eq!(
            wake,
            graph.now() + crate::graph::debt::HELD_RETRY,
            "the held retry's alarm is not the end of its hold",
        );
        assert_eq!(graph.wake_at(graph.now()), Some(wake), "reading the alarm moved it");
        // Halfway through the hold the alarm is still its end: an unconfirmed lease with no hold
        // would look again one hold's time from now instead.
        clock.advance(crate::graph::debt::HELD_RETRY / 2);
        assert_eq!(graph.wake_at(graph.now()), Some(wake), "the hold did not hold the alarm");

        // Control: at the end of the hold, with the lock free, the same retry is started.
        clock.advance(wake.saturating_duration_since(clock.now()));
        drop(held);
        graph.drive();
        assert_eq!(graph.queued_builds(), 1, "the retry was not started once its hold ran out");
        assert!(!lease.is_superseded());
    }

    /// A first build refused by the lease is retried by its owner, like a reload is: the
    /// failure itself arms the alarm, with no drift needed to have arrived meanwhile.
    #[test]
    fn a_refused_first_build_is_owed_a_retry() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.record_load_failure(false, LoadFailure::refused("the lease was busy"));
        assert!(matches!(graph.status(), GraphStatus::Failed(_)));
        assert_eq!(
            graph.debt_standing(std::time::Instant::now()).failed,
            Some(crate::graph::debt::Ripeness::Now),
            "a refused first build has no owner for its retry",
        );
    }

    /// End-to-end through `GraphState`: a first use builds the SQLite graph off
    /// the workspace and serves overview/node/neighbors from the opened handle.
    #[test]
    fn loads_workspace_and_serves_graph() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let snap = graph.snapshot().expect("ready graph snapshots an opened handle");
        let gdb = &snap.graph;

        let overview = gdb.overview(10, None).expect("overview");
        assert_eq!(overview.edges, 1, "Клиент.Главная → Сервер.Считать is one resolved edge");
        assert_eq!(overview.client_to_server_edges, 1);

        let node = gdb
            .node("method/common/Сервер/Считать", ide::GraphDetail::Names, None)
            .expect("query")
            .expect("durable id resolves from the on-disk graph");
        assert_eq!(node.node.name, "Считать");
        assert_eq!(node.node.dispatch, vec!["server"]);
        assert_eq!(node.node.qualified, None, "code nodes do not serve qualified");

        // Callers traversal reaches the client method via the resolved edge.
        let callers = gdb
            .neighbors(
                &ide::NeighborsParams {
                    id: "method/common/Сервер/Считать",
                    dir: ide::Direction::In,
                    depth: 1,
                    max_nodes: 50,
                    detail: ide::GraphDetail::Names,
                    provenance_filter: Vec::new(),
                    edge_kind_filter: Vec::new(),
                    call_sites: false,
                    max_call_sites: 0,
                },
                None,
            )
            .expect("query")
            .expect("neighbors resolve");
        assert!(callers.nodes.iter().any(|n| n.id == "method/common/Клиент/Главная"));
        // The root endpoint is elided from served edges (absent = root), matching
        // the in-memory serve path.
        let edge = callers.edges.iter().find(|e| e.to.is_none()).expect("edge into the root");
        assert_eq!(edge.from.as_deref(), Some("method/common/Клиент/Главная"));
    }

    #[test]
    fn explicit_cache_layout_builds_graph_outside_workspace() {
        let workspace = stdx::test_temp::tempdir().unwrap();
        let cache = stdx::test_temp::tempdir().unwrap();
        let root = workspace.path();
        sample_workspace(root);
        let layout = crate::cache::WorkspaceCacheLayout::from_root(cache.path().to_path_buf());

        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), layout.clone());
        graph.ensure_loading();
        wait_ready(&graph);

        assert!(layout.graph_db_path().exists());
        assert!(!root.join(".build").exists());
    }

    /// A cached build that still matches the workspace is republished as-is — no
    /// rebuild — so its `revision` and `built_at` survive the load.
    #[test]
    fn reuses_a_matching_cached_build() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, workspace_fingerprint(root));

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        // Reused: the served revision is the cache's (7); a rebuild would reset it to 1.
        let snap = graph.snapshot().expect("ready graph snapshots");
        assert_eq!(snap.generation, 7, "served the cached revision, not a fresh build");
        // The file was not rewritten — its build timestamp is untouched.
        assert_eq!(meta_string(&graph_db_path(root), "built_at"), "cached-build-sentinel");
    }

    #[test]
    fn fresh_generation_reuses_completed_cache() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, workspace_fingerprint(root));
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let path = cache.graph_db_path();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();

        let previous = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        previous.release();
        let fresh = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        assert!(fresh.owns_caches_now(), "the new process claims the released workspace");
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache)
            .with_lease(fresh.clone());
        graph.ensure_loading();
        wait_ready(&graph);

        let snapshot = graph.snapshot().expect("the completed compatible cache is adopted");
        assert_eq!(snapshot.generation, 7, "no builder reset the cached revision");
        assert_eq!(meta_string(&path, "built_at"), "cached-build-sentinel");
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), before);
        fresh.release();
    }

    /// Test shorthand for the profile recompute: pairs the enumeration with the
    /// snapshot it came from, as the production incremental path does.
    fn recompute_profiles_for_test(
        root: &Path,
        changed: &[std::path::PathBuf],
    ) -> anyhow::Result<rustc_hash::FxHashMap<String, crate::graph_db::ModuleProfile>> {
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        crate::graph_db::recompute_module_profiles(&project, &universe.files, changed)
    }

    /// Test shorthand for the incremental patch: ONE loaded snapshot and ONE
    /// scanned universe feed the body-only update, as production does.
    fn update_bodies_for_test(
        root: &Path,
        src: &Path,
        out: &Path,
        changed: &[std::path::PathBuf],
        batch_size: usize,
        meta: &crate::graph_db::GraphMeta,
    ) -> anyhow::Result<ide::GraphBuildSummary> {
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        update_graph_database_bodies(
            &project,
            &universe,
            src,
            out,
            changed,
            BatchBudget::files(batch_size),
            meta,
        )
    }

    /// Test shorthand for the production pairing: ONE loaded snapshot and ONE
    /// scanned universe feed a whole-config build.
    fn build_whole_graph(
        root: &Path,
        out: &Path,
        batch_size: usize,
        meta: &crate::graph_db::GraphMeta,
    ) -> anyhow::Result<ide::GraphBuildSummary> {
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        build_graph_database(&project, &universe, out, BatchBudget::files(batch_size), meta)
    }

    fn declare_scoped_extension(root: &Path, name: &str, relative_path: &str) {
        fs::write(
            root.join("bsl-analyzer.toml"),
            format!(
                "[source]\nroot = \".\"\nextensions = [{{ name = {name:?}, path = {relative_path:?}, scope = \"InfoBase\" }}]\n"
            ),
        )
        .unwrap();
    }

    #[test]
    fn borrowed_form_graph_is_independent_of_batch_size() {
        fn copy_dir(from: &Path, to: &Path) {
            fs::create_dir_all(to).unwrap();
            for entry in fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let target = to.join(entry.file_name());
                if entry.file_type().unwrap().is_dir() {
                    copy_dir(&entry.path(), &target);
                } else {
                    fs::copy(entry.path(), target).unwrap();
                }
            }
        }

        let fixture = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../bsl-metadata/fixtures/extension_metadata"
        ));
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let base = root.join("src/cf/Base");
        copy_dir(&fixture.join("base"), &base);
        let extension = root.join("src/cfe/Расширение");
        copy_dir(&fixture.join("extension"), &extension);
        let tests = root.join("src/cfe/ProjectYAxUnitTests");
        fs::create_dir_all(&tests).unwrap();
        fs::write(tests.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(
            &tests,
            "КонтрольТестов",
            true,
            "&НаСервере\nПроцедура Проверить() Экспорт\nКонецПроцедуры",
        );
        fs::write(root.join("bsl-analyzer.toml"), r#"[source]
root = "src/cf/Base"
extensions = [
  { name = "Расширение", path = "src/cfe/Расширение", scope = "InfoBase" },
  { name = "ProjectYAxUnitTests", path = "src/cfe/ProjectYAxUnitTests", scope = "InfoBase", dependsOn = ["Расширение"] },
]
"#).unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        assert_eq!(project.configs.paths.len(), 3);
        assert_eq!(
            project.configs.extension_scopes,
            [
                None,
                Some(bsl_metadata::ExtensionScope::InfoBase),
                Some(bsl_metadata::ExtensionScope::InfoBase)
            ]
        );
        assert_eq!(
            project.configs.closures[2],
            [1],
            "dependent root retains its selected extension"
        );

        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let one_batch = root.join(".build/one-batch.db");
        let all_batches = root.join(".build/all-modules.db");
        fs::create_dir_all(one_batch.parent().unwrap()).unwrap();
        build_whole_graph(root, &one_batch, 1, &meta).expect("single-file batches build");
        build_whole_graph(root, &all_batches, usize::MAX, &meta)
            .expect("the whole workspace batch builds");

        let one = dump_data(&one_batch);
        let all = dump_data(&all_batches);
        assert_eq!(
            one, all,
            "nodes, edges, degree and unresolved addresses match across batch sizes"
        );
        assert!(
            one.0.iter().any(|row| row.contains("КонтрольТестов") && row.contains("Проверить")),
            "the dependent root participates in both graph builds"
        );
        assert!(
            one.0.iter().any(|row| {
                row.contains("form_attr/Document/Заказ/ФормаДокумента/БазовыйРеквизитФормы")
            }),
            "batch size one must retain the inherited base-form attribute"
        );
    }

    /// Staleness is more than a fingerprint comparison: either bracketing scan
    /// failing to cover the whole tree loses the freshness claim even when the
    /// fingerprints match exactly.
    #[test]
    fn coherence_is_lost_to_an_unclean_scan_even_with_equal_fingerprints() {
        let fp = crate::graph_db::GraphFp::default();
        let moved = crate::graph_db::GraphFp { files: 1, ..Default::default() };
        assert!(!publish_force_stale(fp, fp, true, true), "clean equal brackets publish clean");
        assert!(publish_force_stale(fp, moved, true, true), "a moved tree straddles");
        assert!(publish_force_stale(fp, fp, false, true), "a short pre-scan cannot claim the tree");
        assert!(
            publish_force_stale(fp, fp, true, false),
            "a short post-scan with equal fingerprints is exactly what the comparison cannot see"
        );
    }

    #[test]
    fn incomplete_coverage_without_observed_drift_is_not_a_build_straddle() {
        let fp = crate::graph_db::GraphFp::default();
        let moved = crate::graph_db::GraphFp { files: 1, ..Default::default() };
        assert!(!build_candidate_observed_straddle(fp, fp, false));
        assert!(build_candidate_observed_straddle(fp, moved, false));
        assert!(build_candidate_observed_straddle(fp, fp, true));
    }

    /// Fresh adoption needs a clean scan behind the compared value: equality
    /// against a fingerprint that describes only part of the tree proves nothing.
    #[test]
    fn fresh_adoption_requires_a_clean_matching_scan() {
        let fp = crate::graph_db::GraphFp::default();
        let moved = crate::graph_db::GraphFp { files: 1, ..Default::default() };
        assert!(cache_is_reusable(false, fp, fp, true));
        assert!(!cache_is_reusable(true, fp, fp, true), "a straddled build is never coherent");
        assert!(!cache_is_reusable(false, fp, moved, true), "the workspace moved");
        assert!(
            !cache_is_reusable(false, fp, fp, false),
            "an unclean scan's fingerprint matching the stored one proves nothing"
        );
    }

    /// A subtree the scan cannot enter — even an EMPTY one, invisible to the
    /// fingerprint — must mark the published build `force_stale`.
    #[cfg(unix)]
    #[test]
    fn a_publication_with_a_hidden_subtree_is_marked_force_stale() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let closed = root.join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            // Permissions do not bind this user (UID 0): the input cannot exist.
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        assert_eq!(
            meta_string(&graph_db_path(root), "force_stale"),
            "1",
            "an unreadable empty subtree leaves the fingerprints equal — only the \
             scan verdict can catch it"
        );
        // While the subtree stays hidden, the marker must NOT drive a rebuild
        // loop: every rebuild would come out unclean again.
        {
            let snap = graph.snapshot().expect("ready graph snapshots");
            let fresh = graph.freshness(&snap);
            assert!(fresh.stale, "a force_stale build is served as stale");
            assert_eq!(fresh.reload, "none", "an unclean scan must not chase its own tail");
        }

        // A supported edit in the visible tree remains usable while the unrelated subtree is
        // unreadable. The replacement stays force_stale and its partial graph matches a cold
        // projection of exactly the same visible workspace.
        write(
            root,
            "CommonModules/Клиент/Ext/Module.bsl",
            "&НаКлиенте\nПроцедура Главная() Экспорт\nСервер.Считать();\nСервер.Считать();\nКонецПроцедуры",
        );
        graph.run_load(false);
        assert_eq!(meta_string(&graph_db_path(root), "force_stale"), "1");
        let snapshot = graph.snapshot().expect("degraded graph remains available");
        assert!(graph.freshness(&snapshot).stale, "partial coverage never becomes fresh");
        drop(snapshot);
        let cold = root.join("cold-partial-body-edit.db");
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&graph_db_path(root)), graph_projection(&cold));

        // Once the tree heals, the SAME fingerprints plus a clean scan retire the
        // incoherent build with exactly one fresh rebuild.
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        *lock_recover(&graph.scan) = None;
        let claimed = {
            let snap = graph.snapshot().expect("ready graph snapshots");
            graph.freshness(&snap).reload == "running"
        };
        assert!(claimed, "recovery must schedule the clean rebuild the marker was waiting for");
        wait_until_within(
            &graph,
            test_utils::wait::hang_guard(Duration::from_secs(3)),
            "the recovery rebuild to publish a snapshot no longer marked force_stale",
            || meta_string(&graph_db_path(root), "force_stale") == "0",
        );
    }

    /// The positive control for the verdict wiring: a healthy tree publishes clean.
    #[test]
    fn a_publication_over_a_healthy_tree_is_not_force_stale() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        assert_eq!(meta_string(&graph_db_path(root), "force_stale"), "0");
    }

    /// A matching cache is NOT adopted as fresh when the scan behind the comparison
    /// could not cover the whole tree: an unreadable EMPTY subtree changes no stats
    /// row, so the fingerprints still match — only the verdict refuses.
    #[cfg(unix)]
    #[test]
    fn a_cache_is_not_adopted_fresh_over_an_unclean_scan() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, workspace_fingerprint(root));
        let closed = root.join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let graph = GraphState::for_workspace(root.to_path_buf());
        let adopted = graph.try_publish_cached(root, 0);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(matches!(adopted, PublishAttemptOutcome::FallBack));
        assert!(
            matches!(graph.try_publish_cached(root, 0), PublishAttemptOutcome::Published),
            "the same cache is adopted once the scan is clean"
        );
    }

    /// The build lowers the PRE-scanned universe: a file landing between the
    /// pre-scan and the build is absent from the persisted `files` rows, and the
    /// post-scan bracket reports the straddle instead.
    #[test]
    fn the_build_does_not_see_files_added_after_the_pre_scan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let project = crate::graph::ProjectSnapshot::load(root);
        let pre = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        let fp_pre = crate::graph::scan::fingerprint_of_project(
            &pre.stats,
            &project,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .unwrap();

        write_common_module(root, "Опоздавший", true, "Процедура П() Экспорт КонецПроцедуры");

        let out = root.join(".build/graph.db");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_graph_database(
            &project,
            &pre,
            &out,
            GRAPH_BUILD_BATCH,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: fp_pre,
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .unwrap();

        let late_rows: i64 = Connection::open(&out)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path LIKE '%Опоздавший%'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(late_rows, 0, "the files table describes the universe the build lowered");

        // The straddle bracket is what reports the late file instead.
        let post = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        let fp_post = crate::graph::scan::fingerprint_of_project(
            &post.stats,
            &project,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .unwrap();
        assert!(publish_force_stale(fp_pre, fp_post, pre.clean(), post.clean()));
    }

    /// A config edit may change only the declared spelling of a root while preserving
    /// canonical graph topology. Even then the publication must carry roots from its frozen
    /// pre-build project, not reload the newer project after the build.
    #[cfg(unix)]
    #[test]
    fn published_roots_come_from_the_same_project_snapshot_as_the_graph() {
        use std::os::unix::fs::symlink;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let configuration = root.join("cf");
        fs::create_dir_all(&configuration).unwrap();
        fs::write(configuration.join("Configuration.xml"), "<Configuration/>").unwrap();
        sample_workspace(&configuration);
        symlink(&configuration, root.join("alias-a")).unwrap();
        symlink(&configuration, root.join("alias-b")).unwrap();
        fs::write(root.join("bsl-analyzer.toml"), "[source]\nroot = \"alias-a\"\n").unwrap();

        let excluded: Vec<_> =
            crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let pre = crate::graph::universe::ScannedUniverse::scan_excluding(
            &project.scan_roots,
            &project.excluded,
        );
        fs::write(root.join("bsl-analyzer.toml"), "[source]\nroot = \"alias-b\"\n").unwrap();

        let graph = GraphState::for_workspace(root.to_path_buf());
        let built = build_and_publish_scanned(root, &project, &pre, 1, &graph, None).unwrap();
        let published = built.search_roots.as_ref().unwrap();
        let live =
            crate::graph::ProjectSnapshot::load_excluding(root, &excluded).search_roots.unwrap();

        assert!(published.configuration().unwrap().ends_with("alias-a"));
        assert!(live.configuration().unwrap().ends_with("alias-b"));
        assert_eq!(
            built.fingerprint,
            crate::graph::scan::workspace_fingerprint(root),
            "the alias-only edit is deliberately invisible to GraphFp"
        );
    }

    /// One full publication is exactly TWO traversals: the shared pre-scan and the
    /// straddle bracket's post-scan. A third walk means some pass walked on its
    /// own — the regression this whole seam exists to prevent. Counted through the
    /// scanner's own per-thread counter: both scans of a publication are initiated
    /// on the calling thread, and parallel tests cannot pollute the reading.
    #[test]
    fn a_full_publication_walks_the_tree_exactly_twice() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());

        let before = project_model::source_set::scans_performed_on_thread();
        let excluded: Vec<_> =
            crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let pre = crate::graph::universe::ScannedUniverse::scan_excluding(
            &project.scan_roots,
            &project.excluded,
        );
        build_and_publish_scanned(root, &project, &pre, 1, &graph, None)
            .expect("the publication succeeds");
        let walks = project_model::source_set::scans_performed_on_thread() - before;

        assert!(walks > 0, "a zero count means the instrumentation broke, not that no walk ran");
        assert_eq!(walks, 2, "pre-scan + straddle post-scan, nothing else");
    }

    #[test]
    fn strict_context_provider_check_rejects_file_drift_and_force_stale() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        build_and_publish_graph_file(root, 1, &graph, None).expect("the graph builds");
        let graph_path = graph.graph_db_path().expect("workspace graph has a cache path");
        let excluded: Vec<_> =
            crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let graph_db = crate::graph_query::GraphDb::open(&graph_path).expect("graph opens");
        assert!(
            crate::graph::scan::graph_matches_live_project_strict(
                &graph_db,
                &project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint()
            ),
            "the provider accepts the complete, current graph"
        );
        drop(graph_db);

        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 2;\nВозврат Значение;\nКонецФункции",
        );
        let changed_project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let graph_db = crate::graph_query::GraphDb::open(&graph_path).expect("graph opens");
        assert!(
            !crate::graph::scan::graph_matches_live_project_strict(
                &graph_db,
                &changed_project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint()
            ),
            "a BSL edit with unchanged topology is not accepted by the provider"
        );
        drop(graph_db);

        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт КонецФункции",
        );
        let restored_project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let graph_db = crate::graph_query::GraphDb::open(&graph_path).expect("graph opens");
        assert!(
            crate::graph::scan::graph_matches_live_project_strict(
                &graph_db,
                &restored_project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint()
            ),
            "restoring the original bytes makes the provider current again"
        );
        drop(graph_db);

        Connection::open(&graph_path)
            .expect("graph opens for metadata update")
            .execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', '1')", [])
            .expect("force-stale metadata is writable in the fixture");
        let graph_db = crate::graph_query::GraphDb::open(&graph_path).expect("graph opens");
        assert!(
            !crate::graph::scan::graph_matches_live_project_strict(
                &graph_db,
                &restored_project,
                bsl_platform::PlatformDataInner::instance().snapshot_fingerprint()
            ),
            "force-stale metadata blocks the provider independently of topology"
        );
    }

    /// One incremental reload is also exactly TWO traversals: the shared pre-scan
    /// (eligibility diff + profiles + fingerprint + patch) and the straddle
    /// bracket's post-scan. Historically this path walked six times.
    #[test]
    fn an_incremental_reload_walks_the_tree_exactly_twice() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        // Body-only: the signature line is untouched, so the fast path is eligible.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 1;\nВозврат Значение;\nКонецФункции",
        );

        let before = project_model::source_set::scans_performed_on_thread();
        let took_fast_path = graph.try_incremental_reload(root, 2, 0);
        let walks = project_model::source_set::scans_performed_on_thread() - before;

        assert!(
            matches!(took_fast_path, PublishAttemptOutcome::Published),
            "a body-only edit takes the incremental path"
        );
        assert!(walks > 0, "a zero count means the instrumentation broke");
        assert_eq!(walks, 2, "shared pre-scan + straddle post-scan, nothing else");
    }

    /// A scan that cannot cover the whole tree disables the incremental path
    /// BEFORE the eligibility diff: a diff against a short scan reads hidden
    /// files as removals, and an unreadable EMPTY subtree does not move the
    /// stats at all — only the verdict can see it.
    #[cfg(unix)]
    #[test]
    fn an_unclean_scan_disables_the_incremental_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 2;\nВозврат Значение;\nКонецФункции",
        );
        let closed = root.join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }

        let refused =
            matches!(graph.try_incremental_reload(root, 2, 0), PublishAttemptOutcome::FallBack);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();

        assert!(refused, "an incomplete scan must fall back to the full rebuild");
        assert!(
            matches!(graph.try_incremental_reload(root, 3, 0), PublishAttemptOutcome::Published),
            "positive control: the same edit goes incremental once the scan is clean"
        );
    }

    #[test]
    fn incremental_publish_propagates_transient_refusal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let lease = crate::workspace_lease::WorkspaceLease::claim_cache(&cache);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache)
            .with_lease(lease.clone());
        graph.ensure_loading();
        wait_ready(&graph);
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗначение = 3;\nВозврат Значение;\nКонецФункции",
        );

        let held = lease.hold_file_lock_for_test();
        let outcome = graph.try_incremental_reload(root, 2, 0);
        drop(held);

        let failure = match outcome {
            PublishAttemptOutcome::Refused(failure) => failure,
            PublishAttemptOutcome::Published => panic!(
                "an eligible incremental publication ignored the refusal; decisions: {:?}",
                lock_recover(&graph.incremental_decisions)
            ),
            PublishAttemptOutcome::FallBack => panic!(
                "an eligible incremental publication fell back before the refusal; decisions: {:?}",
                lock_recover(&graph.incremental_decisions)
            ),
        };
        assert_eq!(failure.reason, LoadFailureReason::TransientRefusal);
        graph.record_load_failure(true, failure);
        assert!(graph.owes_failed());
    }

    /// A cached build whose fingerprint no longer matches the workspace (it moved
    /// since the build) is served immediately as a stale snapshot — answers now beat
    /// "still indexing" — while the pre-claimed catch-up reload replaces it.
    #[test]
    fn serves_stale_cache_and_catches_up() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        seed_cache(root, {
            let mut fp = workspace_fingerprint(root);
            fp.files = fp.files.wrapping_add(1);
            fp
        });

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        // Ready right away: either the stale cache (revision 7) is being served with
        // the catch-up still running, or — on a fast machine over this tiny fixture —
        // the catch-up already published revision 8. Never a from-scratch generation 1.
        let first = graph.snapshot().expect("ready graph snapshots").generation;
        assert!(
            first == 7 || first == 8,
            "the stale cache is served (or already caught up), never rebuilt at 1: {first}"
        );

        // The catch-up publishes past the cached revision and rewrites the file.
        wait_until_within(
            &graph,
            test_utils::wait::hang_guard(Duration::from_secs(5)),
            "the catch-up reload to publish past the cached revision",
            || graph.snapshot().map(|s| s.generation) == Some(8),
        );
        assert_ne!(meta_string(&graph_db_path(root), "built_at"), "cached-build-sentinel");
    }

    /// The event-maintained map's fold must be bit-identical to the walk's fold, or
    /// freshness would report phantom drift after every hub-patched entry.
    #[test]
    fn fp_map_fold_matches_walk_fold() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let walk = workspace_fingerprint(root);
        let excluded: Vec<_> =
            crate::cache::WorkspaceCacheLayout::for_workspace(root).exclusions(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &excluded);
        let stats = crate::graph::scan::scan_stats_over_roots_excluding(
            &project.scan_roots,
            &project.excluded,
        )
        .0;
        let via_map = crate::graph::scan::portable_fingerprint_of(
            &stats,
            project.search_roots.as_ref(),
            project.portable_topology,
            bsl_platform::PlatformDataInner::instance().snapshot_fingerprint(),
        )
        .unwrap();
        assert_eq!(via_map, walk, "map fold == walk fold");
    }

    /// A cached build flagged `force_stale` (it straddled a disk write and was never
    /// a coherent snapshot) is never reused even if its fingerprint matches.
    #[test]
    fn rebuilds_when_cached_build_is_force_stale() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let fp = workspace_fingerprint(root);
        seed_cache(root, fp);
        Connection::open(graph_db_path(root))
            .unwrap()
            .execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', '1')", [])
            .unwrap();

        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        let snap = graph.snapshot().expect("ready graph snapshots");
        assert_eq!(snap.generation, 1, "force_stale cache rebuilt at generation 1");
        assert_ne!(meta_string(&graph_db_path(root), "built_at"), "cached-build-sentinel");
    }

    /// The graph's half of the node: it cannot PREVENT the loss (an unreadable module
    /// yields no rows to any build), so it must not be silent about it. The artefact
    /// records which modules it could not read, and a patch never clears an inherited
    /// one — only a build that rewrites the module restores its rows.
    #[test]
    fn an_unreadable_module_is_recorded_in_the_artefact() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let blind = root.join("CommonModules/Слепой/Ext/Module.bsl");
        fs::create_dir_all(blind.parent().unwrap()).unwrap();
        fs::write(&blind, [0xFF, 0xFE]).unwrap();

        let out = root.join(".build/bsl-graph.db");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        crate::graph_db::build_graph_database(
            &project,
            &universe,
            &out,
            stdx::batch::BatchBudget::files(1),
            &meta,
        )
        .expect("graph database builds");

        // The walk verdict cannot see this: `stat` needs no read permission.
        assert!(universe.clean(), "the tree walk is clean, which is exactly the trap");

        {
            // No intermediate write: the BUILDER records the key, so an artefact is
            // never at the current schema version while silently claiming zero holes.
            let conn = Connection::open(&out).unwrap();
            let stored = crate::graph_db::read_unread_paths(&conn);
            assert!(
                stored.iter().any(|p| p.path.replace('\\', "/").ends_with("Слепой/Ext/Module.bsl")),
                "the builder records the module it could not read: {stored:?}"
            );
            // ONE path, not one per pass: `open_batch` is called by every pass, and a
            // counter would multiply the same file.
            assert_eq!(stored.len(), 1);
        }

        // Positive control: the same tree, readable, records nothing.
        fs::write(&blind, "&НаСервере\nПроцедура Пусто() Экспорт КонецПроцедуры").unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        let out2 = root.join(".build/bsl-graph2.db");
        crate::graph_db::build_graph_database(
            &project,
            &universe,
            &out2,
            stdx::batch::BatchBudget::files(1),
            &meta,
        )
        .expect("graph database builds");
        let conn = Connection::open(&out2).unwrap();
        assert!(
            crate::graph_db::read_unread_paths(&conn).is_empty(),
            "control: nothing unread over a readable tree"
        );
    }

    /// A patch may only speak about the modules it rewrote. Its index pass opens the
    /// WHOLE universe, so it learns about holes it neither deleted nor replaced rows
    /// for — and recording one would claim rows are absent when they are merely stale,
    /// with no way back: the inherited set is released only for paths a later patch
    /// rewrites, and a module nobody edits is never rewritten again.
    #[test]
    fn a_patch_records_only_the_holes_whose_rows_it_rewrote() {
        let dir = stdx::test_temp::tempdir().unwrap();
        // The artefact keys rows by the walk's canonical spelling, and production
        // hands the patch paths from that same walk. A root reached through a link
        // (the temp dir is one on macOS) would have this stand comparing spellings
        // production never compares.
        let root = &dir.path().canonicalize().unwrap();
        sample_workspace(root);
        write_common_module(
            root,
            "Сосед",
            true,
            "&НаСервере\nПроцедура Соседняя() Экспорт КонецПроцедуры",
        );
        let bystander = root.join("CommonModules/Сосед/Ext/Module.bsl");

        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let src = root.join(".build/bsl-graph.db");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        build_whole_graph(root, &src, 1, &meta).expect("the whole graph builds");
        let roots = crate::graph::ProjectSnapshot::load(root).search_roots.unwrap();
        let rows_before = node_rows_for(&src, &bystander, &roots);
        assert!(rows_before > 0, "the neighbour is in the artefact to begin with");

        // The neighbour goes dark, and someone else is edited. The patch never touches
        // the neighbour's rows — they stay exactly as the build left them.
        fs::write(&bystander, [0xFF, 0xFE]).unwrap();
        let edited = root.join("CommonModules/Сервер/Ext/Module.bsl");
        fs::write(&edited, "&НаСервере\nПроцедура Правка() Экспорт КонецПроцедуры").unwrap();
        let out = root.join(".build/bsl-graph-patched.db");
        update_bodies_for_test(root, &src, &out, &[edited], 1, &meta).expect("the patch applies");

        let conn = Connection::open(&out).unwrap();
        assert_eq!(
            node_rows_for(&out, &bystander, &roots),
            rows_before,
            "the patch left the neighbour's rows in place"
        );
        assert!(
            crate::graph_db::read_unread_paths(&conn).is_empty(),
            "so it must not report the neighbour as a module the artefact is missing: {:?}",
            crate::graph_db::read_unread_paths(&conn)
        );
        drop(conn);

        // Positive control, without which the filter above could be silently swallowing
        // every hole: the SAME unreadable module, this time inside the patch. Its rows
        // are deleted and nothing replaces them, so now the artefact owes the record.
        let dark = root.join(".build/bsl-graph-dark.db");
        update_bodies_for_test(root, &out, &dark, std::slice::from_ref(&bystander), 1, &meta)
            .expect("the patch applies over an unreadable module");
        let conn = Connection::open(&dark).unwrap();
        assert_eq!(node_rows_for(&dark, &bystander, &roots), 0, "its rows went with the patch");
        assert!(
            crate::graph_db::read_unread_paths(&conn)
                .iter()
                .any(|p| p.path.replace('\\', "/").ends_with("Сосед/Ext/Module.bsl")),
            "and a module the patch could not lower IS recorded"
        );
        drop(conn);

        // And the record is released by the pass that restores the rows, not before.
        fs::write(&bystander, "&НаСервере\nПроцедура Снова() Экспорт КонецПроцедуры").unwrap();
        let healed = root.join(".build/bsl-graph-healed.db");
        update_bodies_for_test(root, &dark, &healed, std::slice::from_ref(&bystander), 1, &meta)
            .expect("the patch applies over the restored module");
        let conn = Connection::open(&healed).unwrap();
        assert!(node_rows_for(&healed, &bystander, &roots) > 0, "the rows are back");
        assert!(
            crate::graph_db::read_unread_paths(&conn).is_empty(),
            "so the record goes with them"
        );
    }

    /// Node rows the artefact holds for one module, keyed exactly as the builder stores it.
    fn node_rows_for(db: &Path, module: &Path, roots: &bsl_search::WorkspaceRoots) -> i64 {
        let key = roots.key_of_path(module).expect("the module belongs to the workspace");
        let conn = Connection::open(db).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE file_root_id = ?1 AND file_path = ?2",
            rusqlite::params![key.root_id, key.path],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// The streaming SQLite build must reproduce the in-memory graph: identical
    /// node-kind tallies, edge counts, durable ids, dispatch and in-degree.
    #[test]
    fn sqlite_build_matches_in_memory_graph() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let analysis = Analysis::from_database(db.clone());
        let overview =
            analysis.graph_overview(GRAPH_SOURCE_ROOT, Some(&ide::StripRoot::resolve(root)), 10);

        let out = root.join(".build/bsl-graph.db");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        let summary = build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        assert_eq!(summary.edges, overview.edges);

        let conn = Connection::open(&out).unwrap();
        let count = |sql: &str| -> usize {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize
        };

        assert_eq!(count("SELECT COUNT(*) FROM nodes"), overview.nodes);
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='method'"), overview.methods);
        // `overview.modules` is the true distinct-module population (every module that owns a
        // method, plus any persisted module-body node), so it is >= the module rows actually
        // stored — module nodes are synthesized on demand, not generally persisted.
        let stored_module_rows = count("SELECT COUNT(*) FROM nodes WHERE kind='module'");
        assert!(
            overview.modules >= stored_module_rows,
            "reported modules {} >= stored module rows {stored_module_rows}",
            overview.modules,
        );
        assert!(overview.modules > 0, "the sample workspace has code modules");
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='mdo'"), overview.mdos);
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='attribute'"), overview.attributes);
        assert_eq!(count("SELECT COUNT(*) FROM edges"), overview.edges);
        assert_eq!(
            count("SELECT COUNT(*) FROM edges WHERE crosses=1"),
            overview.client_to_server_edges
        );
        assert_eq!(
            count("SELECT COUNT(*) FROM edges WHERE provenance='resolved'"),
            *overview.edge_provenance.get("resolved").unwrap_or(&0)
        );

        let (name, dispatch): (String, String) = conn
            .query_row(
                "SELECT name, dispatch FROM nodes WHERE id = ?1",
                rusqlite::params!["method/common/Сервер/Считать"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((name.as_str(), dispatch.as_str()), ("Считать", "server"));

        let in_degree: i64 = conn
            .query_row(
                "SELECT degree FROM in_degree WHERE id = 'method/common/Сервер/Считать'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_degree, 1, "Сервер.Считать is called once");
    }

    /// `edge_kinds` narrows a neighbours query to the requested edge kinds: a method with
    /// both a `call` and a `query_ref` out-edge returns both unfiltered, only the query_ref
    /// edge under `edge_kinds=["query_ref"]`.
    #[test]
    fn neighbors_edge_kinds_filter_isolates_one_kind() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт КонецПроцедуры",
        );
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nБета.ШагБ();\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");

        let mk = |kinds: Vec<String>| ide::NeighborsParams {
            id: "method/common/Альфа/ШагА",
            dir: ide::Direction::Out,
            depth: 1,
            max_nodes: 50,
            detail: ide::GraphDetail::Names,
            provenance_filter: Vec::new(),
            edge_kind_filter: kinds,
            call_sites: false,
            max_call_sites: 0,
        };

        // Unfiltered: both the call to Бета.ШагБ and the query_ref to Номенклатура.
        let all = gdb.neighbors(&mk(Vec::new()), None).unwrap().unwrap();
        let all_kinds: Vec<&str> = all.edges.iter().map(|e| e.kind).collect();
        assert!(all_kinds.contains(&"call"), "kinds: {all_kinds:?}");
        assert!(all_kinds.contains(&"query_ref"), "kinds: {all_kinds:?}");
        // Grouped distribution mirrors the edges; nothing was capped here.
        assert_eq!(all.by_kind.get("call"), Some(&1), "by_kind: {:?}", all.by_kind);
        assert_eq!(all.by_kind.get("query_ref"), Some(&1), "by_kind: {:?}", all.by_kind);
        assert_eq!(all.by_provenance.values().sum::<usize>(), all.edges.len());
        assert!(!all.connectors_dropped, "no nodes capped, so no connectors dropped");

        // Out-direction traversal reports its callees and no callers.
        assert_eq!(all.out_total, Some(2), "two callees (Бета.ШагБ + Номенклатура query)");
        assert_eq!(all.in_total, None, "dir=out reports no caller count");

        // dir=both surfaces directional fan-out: 2 callees, 0 callers of ШагА.
        let both = gdb
            .neighbors(
                &ide::NeighborsParams {
                    id: "method/common/Альфа/ШагА",
                    dir: ide::Direction::Both,
                    depth: 1,
                    max_nodes: 50,
                    detail: ide::GraphDetail::Names,
                    provenance_filter: Vec::new(),
                    edge_kind_filter: Vec::new(),
                    call_sites: false,
                    max_call_sites: 0,
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(both.out_total, Some(2), "both: callees counted");
        assert_eq!(both.in_total, Some(0), "both: no callers of ШагА");

        // edge_kinds=["query_ref"] keeps only the query_ref edge.
        let qr = gdb.neighbors(&mk(vec!["query_ref".to_owned()]), None).unwrap().unwrap();
        assert!(!qr.edges.is_empty(), "query_ref edge present");
        assert!(qr.edges.iter().all(|e| e.kind == "query_ref"), "edges: {:?}", qr.edges);
    }

    /// A query for the data composition writes an optional join in braces. It reads the joined
    /// table all the same, so the method has the edges it has without the braces.
    #[test]
    fn a_table_joined_in_braces_is_read_like_one_joined_without_them() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_with_attributes(root, "Контрагенты", 2);
        let query = |joined: &str| {
            format!(
                "\"ВЫБРАТЬ Н.Код ИЗ Справочник.Номенклатура КАК Н\n\
                 |{joined}\""
            )
        };
        let join = "ЛЕВОЕ СОЕДИНЕНИЕ Справочник.Контрагенты КАК К ПО К.ИНН = Н.Код";
        write_common_module(
            root,
            "Альфа",
            true,
            &format!(
                "Функция БезСкобок() Экспорт\nВозврат {};\nКонецФункции\n\
                 Функция ВСкобках() Экспорт\nВозврат {};\nКонецФункции\n\
                 Функция Незакрытая(Условие) Экспорт\nВозврат {} + Условие + \"}}\";\nКонецФункции\n\
                 Функция БезСоединения() Экспорт\nВозврат {};\nКонецФункции\n",
                query(join),
                query(&format!("{{{join}}}")),
                query(&format!("{{{join}")),
                query(""),
            ),
        );

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let reads = |method: &str| {
            let answer = gdb
                .neighbors(
                    &ide::NeighborsParams {
                        id: &format!("method/common/Альфа/{method}"),
                        dir: ide::Direction::Out,
                        depth: 1,
                        max_nodes: 50,
                        detail: ide::GraphDetail::Names,
                        provenance_filter: Vec::new(),
                        edge_kind_filter: vec!["query_ref".to_owned()],
                        call_sites: false,
                        max_call_sites: 0,
                    },
                    None,
                )
                .unwrap()
                .unwrap();
            let mut targets: Vec<_> = answer.edges.into_iter().filter_map(|edge| edge.to).collect();
            targets.sort();
            targets
        };

        let joined = [
            "attribute/Catalog/Контрагенты/ИНН",
            "mdo/Catalog/Контрагенты",
            "mdo/Catalog/Номенклатура",
        ];
        assert_eq!(reads("БезСкобок"), joined);
        assert_eq!(reads("ВСкобках"), joined);
        assert_eq!(reads("Незакрытая"), joined);
        assert_eq!(reads("БезСоединения"), ["mdo/Catalog/Номенклатура"]);
    }

    /// `node(detail=bodies)` caps its source output at `max_output_tokens`: a tiny budget
    /// truncates the body and flags `budget_exhausted`, a generous budget leaves it whole.
    /// Every node a tool serves says WHERE it is, or why it cannot — silence would read as
    /// "this thing has no place", which is false for a method and true for a metadata object.
    /// The three actions are checked separately because each has its own path to `node_ref`,
    /// and covering only `node` is how `overview` would ship without a location at all.
    #[test]
    fn served_nodes_carry_a_location_or_a_machine_reason() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);

        let id = "method/common/Сервер/Считать";
        let node = gdb
            .node(id, ide::GraphDetail::Names, Some(&roots))
            .unwrap()
            .expect("the method resolves")
            .node;
        let location = node.location.as_ref().expect("a method has a place");
        assert_eq!(location["root_id"], "");
        assert!(
            location["path"].as_str().unwrap().ends_with("CommonModules/Сервер/Ext/Module.bsl"),
            "{location}",
        );
        // The name range must be the NAME: the row stores where the header ends, and
        // publishing that would put the parameter list inside the field.
        assert_eq!(location["range"]["start_line"], location["range"]["end_line"]);
        assert!(location["enclosing_range"]["end_line"].as_u64().unwrap() >= 1);

        // Without the root table there is no pair — the node says so instead of going quiet.
        let rootless =
            gdb.node(id, ide::GraphDetail::Names, None).unwrap().expect("the method resolves").node;
        assert!(rootless.location.is_none());
        assert_eq!(rootless.location_unavailable, Some("roots_unavailable"));

        // `overview` reaches `node_ref` by its own path; a fix applied only to `node` and
        // `neighbors` leaves its methods with neither key, and this is what catches it.
        let overview = gdb.overview(10, Some(&roots)).expect("overview");
        let served: Vec<_> = overview
            .top_by_centrality
            .iter()
            .filter(|n| matches!(n.kind, "method" | "module"))
            .collect();
        assert!(!served.is_empty(), "the fixture has methods in the centrality list");
        for node in served {
            assert!(
                node.location.is_some() ^ node.location_unavailable.is_some(),
                "exactly one of the two keys, got {node:?}",
            );
            assert!(node.location.is_some(), "with a root table it must be the location");
        }
    }

    /// Offsets live in the artefact, text lives on disk, and between a build and its
    /// catch-up reload they disagree. An offset that stayed inside the file still points at
    /// the wrong bytes, so a range built from it is plausible and wrong — the worst kind for
    /// a consumer that cuts text with it. The name is verifiable by slicing, and it gates
    /// BOTH ranges; the pair itself stays, because the file is still that file.
    #[test]
    fn a_drifted_file_loses_its_ranges_but_keeps_its_pair() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);
        let id = "method/common/Сервер/Считать";

        // Control: before the drift the node has both ranges.
        let before =
            gdb.node(id, ide::GraphDetail::Names, Some(&roots)).unwrap().expect("resolves").node;
        let before = before.location.expect("a method has a place");
        assert!(before.get("range").is_some(), "{before}");
        assert!(before.get("enclosing_range").is_some(), "{before}");

        // Insert a line ABOVE the method: every stored offset now points that much earlier.
        let module = root.join("CommonModules/Сервер/Ext/Module.bsl");
        let text = fs::read_to_string(&module).unwrap();
        fs::write(&module, format!("// шапка\n{text}")).unwrap();

        let after = GraphDb::open(&out)
            .expect("graph database opens")
            .node(id, ide::GraphDetail::Names, Some(&roots))
            .unwrap()
            .expect("resolves")
            .node;
        let after = after.location.expect("the pair survives: it is still that file");
        assert_eq!(after["path"], before["path"]);
        assert!(
            after.get("range").is_none() && after.get("enclosing_range").is_none(),
            "an unverifiable place is published as the file alone: {after}",
        );
    }

    /// An edit INSIDE the body leaves the declared name exactly where it was, so the name
    /// check passes and cannot notice anything — yet the stored end offset now lands in the
    /// middle of the new text. The end of a declaration is a keyword, so that is what the
    /// stored end is required to land on; without it the answer carries a range that cuts
    /// the wrong bytes.
    #[test]
    fn a_body_edit_drops_the_enclosing_range_while_the_name_survives() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);
        let id = "method/common/Сервер/Считать";

        // Grow the BODY: the name keeps its offset, the closing keyword does not.
        let module = root.join("CommonModules/Сервер/Ext/Module.bsl");
        fs::write(
            &module,
            "&НаСервере\nФункция Считать() Экспорт\n\tА = 1;\n\tВозврат А;\nКонецФункции\n",
        )
        .unwrap();

        let node = GraphDb::open(&out)
            .expect("graph database opens")
            .node(id, ide::GraphDetail::Names, Some(&roots))
            .unwrap()
            .expect("resolves")
            .node;
        let location = node.location.expect("the pair survives");

        assert!(
            location.get("range").is_some(),
            "the name is where it was, so its range is still true: {location}",
        );
        assert!(
            location.get("enclosing_range").is_none(),
            "the stored end no longer lands on the closing keyword: {location}",
        );
    }

    /// A projection reads a node's file only where the bytes are actually used, and the
    /// answers that cannot use them must not pay for a read.
    ///
    /// The two shapes that cannot: `usages` walks its callers with NO root table (so no place
    /// can be built) at `names` (so no signature and no body are asked for), and a `module`
    /// row carries no offsets (so it gets the pair alone) while being projected at `bodies`,
    /// which is what `overview` does for every module it lists.
    ///
    /// A wasted read is invisible in the answer — same JSON either way — so this measures the
    /// read itself: every module file is replaced by a FIFO, whose open blocks until someone
    /// writes. A projection that reads returns nothing within the timeout; one that does not
    /// answers at once. That also makes the check sensitive in the only direction that
    /// matters: it fails when a read comes back, and passes only when none does.
    #[cfg(unix)]
    #[test]
    fn a_projection_that_cannot_use_a_file_does_not_open_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);

        // Everything the graph knows about is read from the database from here on; the
        // sources exist only as a trap.
        for module in ["Клиент", "Сервер"] {
            let path = root.join(format!("CommonModules/{module}/Ext/Module.bsl"));
            fs::remove_file(&path).unwrap();
            let mut mkfifo = std::process::Command::new("mkfifo")
                .arg(&path)
                .spawn()
                .expect("mkfifo runs on this platform");
            let made = crate::graph::test_support::wait_for_child(
                &mut mkfifo,
                test_utils::wait::hang_guard(Duration::from_secs(30)),
                "mkfifo",
            );
            assert!(made.success(), "a FIFO stands in for {module}'s module");
        }

        let (tx, rx) = std::sync::mpsc::channel();
        let out_in_thread = out.clone();
        std::thread::spawn(move || {
            let gdb = GraphDb::open(&out_in_thread).expect("graph database opens");
            // The callers of a method, summarized for `symbol_info`: no root table, `names`.
            let usages = gdb
                .usages("method/common/Сервер/Считать", 5)
                .expect("usages reads the database")
                .expect("the method is in the graph");
            // A module projected at `bodies` — the shape `overview` takes for every module.
            let module = gdb
                .node("module/common/Сервер", ide::GraphDetail::Bodies, Some(&roots))
                .expect("node reads the database")
                .expect("the module resolves")
                .node;
            let _ = tx.send((usages.count, module.location.is_some(), module.source.is_none()));
        });

        let (callers, module_placed, module_without_source) = rx
            .recv_timeout(crate::change_hub::test_support::STATE_CEILING)
            .expect("no projection here can use the bytes, so none may block on reading them");
        assert_eq!(callers, 1, "the fixture has exactly one caller of Считать");
        assert!(module_placed, "the pair costs no I/O and is served without it");
        assert!(module_without_source, "a module row has no offsets to cut a body with");
    }

    #[test]
    fn node_bodies_respect_output_budget() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);

        let id = "method/common/Сервер/Считать";
        // Tiny budget (1 token ≈ 4 chars) truncates the body and flags exhaustion.
        let (tight, tight_completeness) =
            crate::tools::graph::node(&gdb, id, ide::GraphDetail::Bodies, 1, Some(&roots));
        assert_eq!(tight["budget_exhausted"], serde_json::json!(true));
        assert!(tight["node"]["source"].as_str().unwrap().len() <= 4, "{tight:?}");
        // The same fact reaches the envelope as a machine reason, not only as the flag.
        assert_eq!(tight_completeness.to_value()["reasons"][0]["code"], "output_budget");
        // A generous budget keeps the whole body and sets no exhaustion flag.
        let (loose, loose_completeness) =
            crate::tools::graph::node(&gdb, id, ide::GraphDetail::Bodies, 10_000, Some(&roots));
        assert!(loose.get("budget_exhausted").is_none(), "{loose:?}");
        assert!(loose["node"]["source"].as_str().unwrap().contains("Считать"), "{loose:?}");
        assert_eq!(loose_completeness.to_value()["status"], "complete");
    }

    /// A common module with no module-level edge has no stored `module` row, yet
    /// `node(module/common/X)` resolves on demand and lists the module's members; a module
    /// with no methods reports `not_found`.
    #[test]
    fn module_node_resolves_on_demand_and_lists_members() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");

        // The module is NOT a stored node (no module-level edge in the fixture)...
        let stored_module_rows: i64 = Connection::open(&out)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM nodes WHERE id = 'module/common/Сервер'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_module_rows, 0, "module has no stored row");

        // ...yet node(module/common/Сервер) resolves on demand and lists its members.
        let resolved = gdb
            .node("module/common/Сервер", ide::GraphDetail::Names, None)
            .unwrap()
            .expect("resolves");
        assert_eq!(resolved.node.kind, "module");
        let methods = resolved.node.methods.expect("module node carries its methods");
        assert!(
            methods.iter().any(|m| m.id == "method/common/Сервер/Считать" && m.name == "Считать"),
            "members listed: {methods:?}"
        );

        // A module with no methods cannot be synthesized → not_found.
        let missing = gdb.node("module/common/НетТакого", ide::GraphDetail::Names, None).unwrap();
        assert!(missing.is_err(), "module with no members is not_found");
    }

    /// A metadata object reached by a manager call in one module and by an SDBL
    /// query in another, across separate batches (`batch_size = 1`), must get the
    /// SAME durable `Mdo` node id from the streaming build as the in-memory fold.
    /// The build runs call edges across all batches before query edges, mirroring
    /// the fold's Pass-2-then-Pass-3 order, so the first-seen (canonical) spelling —
    /// and thus the id — cannot diverge even when the call and query sites differ in
    /// case.
    #[test]
    fn cross_batch_mdo_node_id_matches_fold() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();

        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write(
            root,
            "Catalogs/Номенклатура.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Номенклатура</Name><CodeLength>9</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#,
        );
        // One module creates via the manager (canonical case), another reads it in a
        // query (upper case). Their batch order is fixed by walk order; the build's
        // global call-before-query order decides the canonical spelling regardless.
        write(
            root,
            "CommonModules/Менеджер/Ext/Module.bsl",
            "Процедура Создать() Экспорт\nСправочники.Номенклатура.СоздатьЭлемент();\nКонецПроцедуры",
        );
        write(
            root,
            "CommonModules/Отчет/Ext/Module.bsl",
            "Процедура Читать() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.НОМЕНКЛАТУРА\";\nКонецПроцедуры",
        );

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let analysis = Analysis::from_database(db);
        let fold =
            analysis.graph_overview(GRAPH_SOURCE_ROOT, Some(&ide::StripRoot::resolve(root)), 50);
        let fold_mdo: Vec<&str> = fold
            .top_by_centrality
            .iter()
            .filter(|n| n.kind == "mdo")
            .map(|n| n.id.as_str())
            .collect();
        assert_eq!(fold_mdo.len(), 1, "exactly one catalog Mdo node in the fold: {fold_mdo:?}");
        let fold_id = fold_mdo[0];

        let out = root.join(".build/bsl-graph.db");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let sqlite_mdo: Vec<String> = {
            let mut stmt = conn.prepare("SELECT id FROM nodes WHERE kind='mdo'").unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(sqlite_mdo.len(), 1, "exactly one catalog Mdo node in SQLite: {sqlite_mdo:?}");
        assert_eq!(
            sqlite_mdo[0], fold_id,
            "cross-batch Mdo node id must be byte-identical to the in-memory fold's"
        );
    }

    /// Serving overview/node/neighbors/source from the SQLite store must produce
    /// JSON byte-identical to the in-memory `ide::Analysis::graph_*` path it
    /// replaces — same fields, signatures, bodies, edges and budget behaviour.
    #[test]
    fn sqlite_serving_matches_in_memory() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let analysis = Analysis::from_database(db);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens and validates");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);

        let id = "method/common/Сервер/Считать";

        let mem_overview = serde_json::to_value(analysis.graph_overview(
            GRAPH_SOURCE_ROOT,
            Some(&ide::StripRoot::resolve(root)),
            10,
        ))
        .unwrap();
        let mut sql_overview =
            serde_json::to_value(gdb.overview(10, Some(&roots)).unwrap()).unwrap();
        for node in sql_overview["top_by_centrality"].as_array_mut().unwrap() {
            if !node["location"].is_null() {
                node.as_object_mut().unwrap().remove("location");
                node["location_unavailable"] = serde_json::json!("roots_unavailable");
            }
        }
        assert_eq!(mem_overview, sql_overview, "overview JSON");

        let mem_node = serde_json::to_value(
            analysis
                .graph_node(
                    GRAPH_SOURCE_ROOT,
                    Some(&ide::StripRoot::resolve(root)),
                    id,
                    ide::GraphDetail::Bodies,
                )
                .unwrap(),
        )
        .unwrap();
        // Source text is read through the current root table. The in-memory graph
        // projection predates persisted locations and therefore carries the explicit
        // roots-unavailable marker; normalize only those location fields for this parity
        // assertion, while keeping the body/signature comparison exact.
        let mut sql_node = serde_json::to_value(
            gdb.node(id, ide::GraphDetail::Bodies, Some(&roots)).unwrap().unwrap(),
        )
        .unwrap();
        sql_node["node"].as_object_mut().unwrap().remove("location");
        sql_node["node"]["location_unavailable"] = serde_json::json!("roots_unavailable");
        assert_eq!(mem_node, sql_node, "node JSON (bodies detail)");

        let params = ide::NeighborsParams {
            id,
            dir: ide::Direction::In,
            depth: 1,
            max_nodes: 50,
            detail: ide::GraphDetail::Signatures,
            provenance_filter: Vec::new(),
            edge_kind_filter: Vec::new(),
            call_sites: false,
            max_call_sites: 0,
        };
        let mem_nb = serde_json::to_value(
            analysis
                .graph_neighbors(GRAPH_SOURCE_ROOT, Some(&ide::StripRoot::resolve(root)), &params)
                .unwrap(),
        )
        .unwrap();
        let mut sql_nb =
            serde_json::to_value(gdb.neighbors(&params, Some(&roots)).unwrap().unwrap()).unwrap();
        // Signature detail reads the source through the answering root table. The in-memory
        // projection carries the explicit roots-unavailable marker for locations, so normalize
        // only those fields on the SQLite nodes and keep the signature/edge JSON strict.
        let normalize_location = |node: &mut serde_json::Value| {
            if !node["location"].is_null() {
                node.as_object_mut().unwrap().remove("location");
                node["location_unavailable"] = serde_json::json!("roots_unavailable");
            }
        };
        normalize_location(&mut sql_nb["root"]);
        for node in sql_nb["nodes"].as_array_mut().unwrap() {
            normalize_location(node);
        }
        assert_eq!(mem_nb, sql_nb, "neighbors JSON");

        // Asking for places is a separate rootless projection. Names detail keeps this check
        // focused on the call-site contract, so neither side needs source bytes for signatures.
        let with_places = ide::NeighborsParams {
            detail: ide::GraphDetail::Names,
            call_sites: true,
            max_call_sites: 20,
            ..params
        };
        let mem_sites = serde_json::to_value(
            analysis
                .graph_neighbors(
                    GRAPH_SOURCE_ROOT,
                    Some(&ide::StripRoot::resolve(root)),
                    &with_places,
                )
                .unwrap(),
        )
        .unwrap();
        let sql_sites =
            serde_json::to_value(gdb.neighbors(&with_places, None).unwrap().unwrap()).unwrap();
        assert_eq!(mem_sites, sql_sites, "neighbors JSON with call sites");
        assert_eq!(
            mem_sites["edges"][0]["call_sites_unavailable"], "roots_unavailable",
            "without a root table a recorded span has no address to publish: {mem_sites}"
        );

        let ids = [id.to_string()];
        let mem_src = serde_json::to_value(analysis.graph_source(
            GRAPH_SOURCE_ROOT,
            Some(&ide::StripRoot::resolve(root)),
            &ids,
            4000,
        ))
        .unwrap();
        let sql_src = serde_json::to_value(gdb.source(&ids, 4000, Some(&roots)).unwrap()).unwrap();
        assert_eq!(mem_src, sql_src, "source JSON");

        // A malformed/unknown id reports NotFound, not an infra error.
        let missing = gdb.node("method/common/Нет/Метод", ide::GraphDetail::Names, None).unwrap();
        assert!(missing.is_err(), "unknown id resolves to a GraphError");
    }

    /// `GraphDb::graph_context` renders a method's outbound facts (dispatch, signature,
    /// calls, metadata reads) from the stored graph — the production source for
    /// embedding enrichment. Reuses `ide::GraphContext::render`, so it is byte-identical
    /// to the in-memory renderer for the same facts.
    #[test]
    fn graph_context_renders_method_outbound_facts_from_sqlite() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        // A client method that calls a server method and reads a catalog via a manager.
        write_common_module(
            root,
            "Вызыватель",
            false,
            "Процедура Делать() Экспорт\n\
             Сервер.Считать();\n\
             Справочники.Контрагенты.НайтиПоКоду();\n\
             КонецПроцедуры",
        );
        write_common_module(root, "Сервер", true, "Функция Считать() Экспорт КонецФункции");

        let (_db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let project = crate::project::at(root).expect("the fixture is a project");
        let (roots, _rejected) = crate::project::workspace_roots(&project, &[]);

        // The calling method carries its signature, its call, and its metadata read.
        let ctx = gdb
            .graph_context("method/common/Вызыватель/Делать", Some(&roots))
            .unwrap()
            .expect("method has graph context");
        assert!(ctx.starts_with("Dispatch: "), "{ctx}");
        assert!(ctx.contains("\nSignature: Процедура Делать() Экспорт\n"), "{ctx}");
        assert!(ctx.contains("\nCalls: Считать\n"), "{ctx}");
        assert!(ctx.contains("\nReads: Справочник.Контрагенты\n"), "{ctx}");

        // A leaf method keeps its signature/dispatch but lists no calls or reads.
        let leaf = gdb
            .graph_context("method/common/Сервер/Считать", Some(&roots))
            .unwrap()
            .expect("leaf context");
        assert!(leaf.contains("Signature: Функция Считать() Экспорт"), "{leaf}");
        assert!(!leaf.contains("Calls:"), "{leaf}");
        assert!(!leaf.contains("Reads:"), "{leaf}");

        // Non-method ids have no graph context.
        assert_eq!(gdb.graph_context("mdo/Catalog/Контрагенты", Some(&roots)).unwrap(), None);

        // The graph-DB-backed provider resolves a chunk (path, symbol) to the same text.
        let generation = gdb.freshness_token().unwrap().0;
        drop(gdb);
        let store = crate::graph::GraphStore::serving_file_for_test(&out, None).unwrap();
        let provider =
            crate::graph_query::GraphDbContextProvider::new(store, generation, Some(&roots), None);
        let via_provider = bsl_search::GraphContextProvider::graph_context(
            &provider,
            "CommonModules/Вызыватель/Ext/Module.bsl",
            "Делать",
            "procedure",
        )
        .expect("provider resolves the method");
        assert!(via_provider.contains("\nCalls: Считать\n"), "{via_provider}");
    }

    /// The fused build streams the search index's chunks from the same parse pass that
    /// produces the graph, attaching each method's graph context. That context must be
    /// byte-identical to `GraphDb::graph_context` for the stored graph (so a chunk
    /// enriched by the fused path keys the same embedding as the round-trip path), and
    /// module-header chunks must carry no context.
    #[test]
    fn fused_chunks_carry_graph_context_matching_stored_graph() {
        #[derive(Default)]
        struct CollectingSink {
            rows: Vec<ide::ChunkRow>,
        }
        impl ide::FusedChunkSink for CollectingSink {
            fn emit_chunks(
                &mut self,
                chunks: &[ide::ChunkRow],
            ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                self.rows.extend_from_slice(chunks);
                Ok(())
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_common_module(
            root,
            "Вызыватель",
            false,
            "Процедура Делать() Экспорт\n\
             Сервер.Считать();\n\
             Справочники.Контрагенты.НайтиПоКоду();\n\
             КонецПроцедуры",
        );
        write_priced_catalog(root, &["Приоритет"]);
        write_common_module(
            root,
            "Сервер",
            true,
            &query_function("Считать", "ВЫБРАТЬ Ц.Приоритет ИЗ Справочник.Товары.Цены КАК Ц"),
        );

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        let mut sink = CollectingSink::default();
        let fused_project = crate::graph::ProjectSnapshot::load(root);
        let fused_universe =
            crate::graph::universe::ScannedUniverse::scan(&fused_project.scan_roots);
        crate::graph_db::build_graph_database_fused(
            &fused_project,
            &fused_universe,
            &out,
            stdx::batch::BatchBudget::files(1),
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
            &mut sink,
        )
        .expect("fused graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");

        let canon_root = root.canonicalize().unwrap();
        let mut methods_checked = 0;
        for row in &sink.rows {
            match row.kind {
                bsl_search::ChunkKind::Procedure | bsl_search::ChunkKind::Function => {
                    let path = std::path::Path::new(&row.path).canonicalize().unwrap();
                    let rel = path.strip_prefix(&canon_root).unwrap();
                    let id = ide::method_id_for_path(rel.to_str().unwrap(), &row.symbol)
                        .expect("durable id");
                    let expected =
                        gdb.graph_context(&id, fused_project.search_roots.as_ref()).unwrap();
                    assert_eq!(
                        row.graph_context, expected,
                        "fused context for {} diverges from the stored graph",
                        row.symbol
                    );
                    methods_checked += 1;
                }
                bsl_search::ChunkKind::ModuleHeader => {
                    assert_eq!(row.graph_context, None, "header chunk must have no context");
                }
            }
        }
        assert_eq!(methods_checked, 2, "both methods should be chunked and checked");

        // The calling method's context carries its call and metadata read.
        let caller = sink.rows.iter().find(|r| r.symbol == "Делать").unwrap();
        let ctx = caller.graph_context.as_deref().expect("caller has context");
        assert!(ctx.contains("\nCalls: Считать\n"), "{ctx}");
        assert!(ctx.contains("\nReads: Справочник.Контрагенты\n"), "{ctx}");

        // A column read names the tabular section it belongs to.
        let reader = sink.rows.iter().find(|r| r.symbol == "Считать").unwrap();
        let ctx = reader.graph_context.as_deref().expect("reader has context");
        assert!(
            ctx.contains("\nReads: Справочник.Товары, Справочник.Товары.Цены.Приоритет\n"),
            "{ctx}"
        );
        let analysis = Analysis::from_database(db);
        let live = (0..files as u32)
            .find_map(|file| analysis.graph_context_for_method(vfs::FileId(file), "Считать"))
            .expect("the live context resolves the reader");
        assert_eq!(live.render(), ctx, "the live context names the column the same way");
    }

    /// Resume/incremental contract for the fused embedding pass. Re-running the fused
    /// writer over an UNCHANGED file must not wipe its already-computed embedding — a
    /// restart resumes instead of paying to re-embed the whole corpus on every graph
    /// rebuild. A CHANGED file must be re-ingested back to a pending (NULL) embedding so
    /// only the change is recomputed.
    #[test]
    fn fused_writer_preserves_embeddings_for_unchanged_files() {
        use ide::FusedChunkSink;

        let dir = stdx::test_temp::tempdir().unwrap();
        let source = dir.path();
        let file = source.join("CommonModule.bsl");
        fs::write(&file, "Процедура Делать() Экспорт\nКонецПроцедуры").unwrap();

        let db_path = source.join("bsl-search.db");
        let mut engine = bsl_search::SearchEngine::fts_only(&db_path).unwrap();

        let abs = file.canonicalize().unwrap().to_string_lossy().replace('\\', "/");
        let row = ide::ChunkRow {
            path: abs,
            symbol: "Делать".to_owned(),
            kind: bsl_search::ChunkKind::Procedure,
            is_export: true,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "Процедура Делать() Экспорт\nКонецПроцедуры".to_owned(),
            graph_context: None,
        };

        {
            let mut writer = FusedChunkWriter::new(
                &mut engine,
                source.to_path_buf(),
                crate::workspace_lease::WorkspaceLease::unmanaged(),
            );
            writer.emit_chunks(std::slice::from_ref(&row)).unwrap();
        }

        // One chunk written; its embedding is still NULL, so it is pending.
        let pending = engine.store().load_pending_embedding_documents("code").unwrap();
        assert_eq!(pending.len(), 1, "the freshly ingested chunk is pending");
        let chunk_id = pending[0].0;

        // Pay for its embedding, then confirm nothing is pending.
        engine.store().set_chunk_embedding(chunk_id, &vec![0.1_f32; 1024]).unwrap();
        assert!(
            engine.store().load_pending_embedding_documents("code").unwrap().is_empty(),
            "after embedding, nothing is pending"
        );

        // Re-run the fused writer over the UNCHANGED file: the embedding must survive.
        {
            let mut writer = FusedChunkWriter::new(
                &mut engine,
                source.to_path_buf(),
                crate::workspace_lease::WorkspaceLease::unmanaged(),
            );
            writer.emit_chunks(std::slice::from_ref(&row)).unwrap();
        }
        assert!(
            engine.store().load_pending_embedding_documents("code").unwrap().is_empty(),
            "an unchanged file keeps its embedding across a fused rebuild (resume, not re-embed)"
        );
        assert_eq!(engine.chunk_count().unwrap(), 1, "no duplicate chunk");

        // Change the file on disk: the next fused pass re-ingests it to a pending
        // embedding, so only the changed file is recomputed.
        fs::write(&file, "Процедура Делать() Экспорт\nВыполнить();\nКонецПроцедуры").unwrap();
        {
            let mut writer = FusedChunkWriter::new(
                &mut engine,
                source.to_path_buf(),
                crate::workspace_lease::WorkspaceLease::unmanaged(),
            );
            writer.emit_chunks(std::slice::from_ref(&row)).unwrap();
        }
        assert_eq!(
            engine.store().load_pending_embedding_documents("code").unwrap().len(),
            1,
            "a changed file is re-ingested back to a pending embedding"
        );
    }

    #[test]
    fn fused_writer_persists_context_only_for_metadata_modules() {
        use ide::FusedChunkSink;

        for rooted in [false, true] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let source = dir.path().join("workspace");
            let metadata = source.join("CommonModules/Eligible/Ext/Module.bsl");
            let epf = source.join("Ext/ObjectModule.bsl");
            fs::create_dir_all(metadata.parent().unwrap()).unwrap();
            fs::create_dir_all(epf.parent().unwrap()).unwrap();
            fs::write(&metadata, "Процедура MetadataMethod()\nКонецПроцедуры").unwrap();
            fs::write(&epf, "Процедура EpfMethod()\nКонецПроцедуры").unwrap();

            let db_path = dir.path().join("search.db");
            let mut engine = bsl_search::SearchEngine::fts_only(&db_path).unwrap();
            if rooted {
                let (roots, rejected) = bsl_search::WorkspaceRoots::build(&source, &source, &[]);
                assert!(rejected.is_empty());
                engine.set_workspace_roots(roots);
            }

            let row = |path: &Path, symbol: &str, context: &str| ide::ChunkRow {
                path: path.canonicalize().unwrap().to_string_lossy().replace('\\', "/"),
                symbol: symbol.to_owned(),
                kind: bsl_search::ChunkKind::Procedure,
                is_export: false,
                annotations: Vec::new(),
                line_start: 1,
                line_end: 2,
                text: format!("Процедура {symbol}()\nКонецПроцедуры"),
                graph_context: Some(context.to_owned()),
            };
            let rows = [
                row(&metadata, "MetadataMethod", "metadata context"),
                row(&epf, "EpfMethod", "path-fallback context"),
            ];
            {
                let mut writer = FusedChunkWriter::new(
                    &mut engine,
                    source.clone(),
                    crate::workspace_lease::WorkspaceLease::unmanaged(),
                );
                writer.emit_chunks(&rows).unwrap();
            }

            let connection = Connection::open(&db_path).unwrap();
            let mut statement = connection
                .prepare(
                    "SELECT f.path,c.graph_context FROM chunks c JOIN files f ON f.id=c.file_id \
                     ORDER BY f.path",
                )
                .unwrap();
            let stored = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(stored.len(), 2, "rooted={rooted}");
            let metadata_context = stored
                .iter()
                .find(|(path, _)| {
                    path.replace('\\', "/").ends_with("CommonModules/Eligible/Ext/Module.bsl")
                })
                .unwrap();
            assert_eq!(metadata_context.1.as_deref(), Some("metadata context"), "rooted={rooted}");
            let epf_context = stored
                .iter()
                .find(|(path, _)| path.replace('\\', "/").ends_with("Ext/ObjectModule.bsl"))
                .unwrap();
            assert_eq!(epf_context.1, None, "rooted={rooted}");
        }
    }

    /// The build parallelises per-module resolution within a batch. A batch holding
    /// several modules that call each other and touch the same metadata object must
    /// still produce the fold's graph exactly — same edges, and the shared `Mdo`
    /// node spelled by whichever module the deterministic (file-order) projection
    /// sees first. Built with a batch large enough to hold every module at once, so
    /// the concurrent `map_with` path is exercised, not the one-module-per-batch case.
    #[test]
    fn parallel_multi_module_batch_matches_in_memory() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write(
            root,
            "Catalogs/Номенклатура.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Номенклатура</Name><CodeLength>9</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#,
        );
        // Both modules touch the catalog through both edge passes — a manager call
        // (Pass 2) and a query (Pass 3) — so the parallel collection of call summaries
        // AND of SDBL query refs is exercised across multiple modules in one batch.
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nБета.ШагБ();\nСправочники.Номенклатура.СоздатьЭлемент();\nЗапрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт\nЗапрос = \"ВЫБРАТЬ Наименование ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let analysis = Analysis::from_database(db);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        // A batch_size far above the module count puts every module in one batch.
        build_whole_graph(
            root,
            &out,
            100,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let project = crate::graph::ProjectSnapshot::load(root);
        let roots = project.search_roots.expect("workspace roots");

        // Overview parity covers node/edge tallies, provenance, and the
        // centrality ranking (whose nodes carry the canonical Mdo spelling).
        let mem_overview = serde_json::to_value(analysis.graph_overview(
            GRAPH_SOURCE_ROOT,
            Some(&ide::StripRoot::resolve(root)),
            10,
        ))
        .unwrap();
        let mut sql_overview =
            serde_json::to_value(gdb.overview(10, Some(&roots)).unwrap()).unwrap();
        for node in sql_overview["top_by_centrality"].as_array_mut().unwrap() {
            if !node["location"].is_null() {
                node.as_object_mut().unwrap().remove("location");
                node["location_unavailable"] = serde_json::json!("roots_unavailable");
            }
        }
        assert_eq!(mem_overview, sql_overview, "overview JSON from a multi-module batch");
        // The module count is the true distinct-module population (both common modules
        // own methods), not just the module nodes that happen to be edge endpoints.
        assert_eq!(sql_overview["modules"], 2, "both common modules counted: {sql_overview}");

        // `resolve` parity: a bare method name yields the same candidates from both paths.
        let mem_resolve = serde_json::to_value(analysis.graph_resolve(
            GRAPH_SOURCE_ROOT,
            Some(&ide::StripRoot::resolve(root)),
            "ШагБ",
            10,
        ))
        .unwrap();
        let sql_resolve = serde_json::to_value(gdb.resolve("ШагБ", 10).unwrap()).unwrap();
        assert_eq!(mem_resolve, sql_resolve, "resolve candidates from a multi-module batch");
        assert!(
            sql_resolve["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["id"] == "method/common/Бета/ШагБ" && c["match"] == "name"),
            "ШагБ resolves to its durable id by name: {sql_resolve}"
        );
        // Guard the coverage: the query pass really produced edges across the batch,
        // so the parallel SDBL collection path is genuinely exercised, not vacuous.
        assert!(
            sql_overview["edge_provenance"]["inferred"].as_u64().unwrap_or(0) >= 2,
            "both modules' queries yield inferred query_ref edges: {sql_overview}"
        );

        // The single catalog Mdo node is reached identically from both modules.
        let mdo_id = "mdo/Catalog/Номенклатура";
        let params = ide::NeighborsParams {
            id: mdo_id,
            dir: ide::Direction::In,
            depth: 1,
            max_nodes: 50,
            detail: ide::GraphDetail::Names,
            provenance_filter: Vec::new(),
            edge_kind_filter: Vec::new(),
            call_sites: false,
            max_call_sites: 0,
        };
        let mem_nb = serde_json::to_value(
            analysis
                .graph_neighbors(GRAPH_SOURCE_ROOT, Some(&ide::StripRoot::resolve(root)), &params)
                .unwrap(),
        )
        .unwrap();
        let sql_nb = serde_json::to_value(gdb.neighbors(&params, None).unwrap().unwrap()).unwrap();
        assert_eq!(mem_nb, sql_nb, "Mdo neighbours from a multi-module batch");
    }

    /// When `max_nodes` cuts through a set of equal-centrality neighbours, the
    /// in-memory and SQLite paths must keep/drop the *same* nodes — both rank by
    /// `(in_degree desc, durable id asc)`. Guards the tie-break parity.
    #[test]
    fn neighbors_tie_break_matches_across_paths() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Ядро", true, "&НаСервере\nФункция Цель() Экспорт КонецФункции");
        // Three callers, each with in-degree 0 — a three-way centrality tie.
        write_common_module(
            root,
            "Вызовы",
            true,
            "&НаСервере\n\
             Процедура А() Экспорт Ядро.Цель(); КонецПроцедуры\n\
             Процедура Б() Экспорт Ядро.Цель(); КонецПроцедуры\n\
             Процедура В() Экспорт Ядро.Цель(); КонецПроцедуры",
        );

        let (db, files) = load_workspace_db(root).expect("workspace loads");
        let analysis = Analysis::from_database(db);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens");

        let params = ide::NeighborsParams {
            id: "method/common/Ядро/Цель",
            dir: ide::Direction::In,
            depth: 1,
            max_nodes: 1,
            detail: ide::GraphDetail::Names,
            provenance_filter: Vec::new(),
            edge_kind_filter: Vec::new(),
            call_sites: false,
            max_call_sites: 0,
        };
        let mem = analysis
            .graph_neighbors(GRAPH_SOURCE_ROOT, Some(&ide::StripRoot::resolve(root)), &params)
            .unwrap();
        let sql = gdb.neighbors(&params, None).unwrap().unwrap();

        assert_eq!(mem.total, 3, "all three tied callers counted");
        assert_eq!(mem.nodes.len(), 1);
        assert_eq!(mem.dropped.len(), 2);
        // Explicit counts: returned matches nodes, dropped_count = total - returned.
        assert_eq!(mem.returned, 1);
        assert_eq!(mem.dropped_count, 2);
        assert_eq!(mem.dropped_count, mem.total - mem.returned);
        // The cut resolves identically on both paths, not just by count.
        assert_eq!(
            serde_json::to_value(&mem).unwrap(),
            serde_json::to_value(&sql).unwrap(),
            "tie-break keeps/drops the same nodes on both paths"
        );
    }

    /// The SQLite reader must keep the in-memory resolver's id semantics: a
    /// malformed id is `BadId` (not `NotFound`), and a metadata id resolves
    /// case-insensitively on its type and object name.
    #[test]
    fn sqlite_serving_bad_id_and_case_insensitive_mdo() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write(
            root,
            "Catalogs/Номенклатура.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Номенклатура</Name><CodeLength>9</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#,
        );
        write(
            root,
            "CommonModules/Менеджер/Ext/Module.bsl",
            "Процедура Создать() Экспорт\nСправочники.Номенклатура.СоздатьЭлемент();\nКонецПроцедуры",
        );

        let files = enumerate_bsl_files(&crate::graph::ProjectSnapshot::load(root)).len();
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("opens");

        let canonical = gdb
            .overview(50, None)
            .unwrap()
            .top_by_centrality
            .iter()
            .find(|n| n.kind == "mdo")
            .map(|n| n.id.clone())
            .expect("a catalog Mdo node");
        assert_eq!(canonical, "mdo/Catalog/Номенклатура");

        // Case-insensitive on the object name and ASCII type segment, and accepting
        // a localized type spelling (Справочник → Catalog).
        for variant in
            ["mdo/Catalog/НОМЕНКЛАТУРА", "mdo/catalog/номенклатура", "mdo/Справочник/Номенклатура"]
        {
            let r = gdb
                .node(variant, ide::GraphDetail::Names, None)
                .unwrap()
                .unwrap_or_else(|e| panic!("{variant} should resolve, got {e:?}"));
            assert_eq!(r.node.id, canonical, "{variant} resolves to the canonical node");
        }

        // Malformed ids are BadId, not NotFound.
        for garbage in ["garbage", "mdo/NoSuchType/X", "method/file/x"] {
            assert!(
                matches!(
                    gdb.node(garbage, ide::GraphDetail::Names, None).unwrap(),
                    Err(ide::GraphError::BadId { .. })
                ),
                "{garbage} must be BadId"
            );
        }
        // Well-formed but absent → NotFound.
        assert!(matches!(
            gdb.node("method/common/Нет/М", ide::GraphDetail::Names, None).unwrap(),
            Err(ide::GraphError::NotFound { .. })
        ));
    }

    #[test]
    fn fingerprint_changes_on_bsl_edit_and_xml_edit() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let base = workspace_fingerprint(root);

        // A `.bsl` body edit (different length) shifts the fingerprint.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт Возврат 1; КонецФункции",
        );
        let after_bsl = workspace_fingerprint(root);
        assert_ne!(base, after_bsl, "a .bsl edit must change the fingerprint");

        // A `.xml` metadata edit must also shift it — graph resolution depends on
        // configuration metadata, not only module text.
        write(root, "CommonModules/Сервер.xml", "<MetaDataObject/>");
        let after_xml = workspace_fingerprint(root);
        assert_ne!(after_bsl, after_xml, "a .xml metadata edit must change the fingerprint");
    }

    /// A `dependsOn`-only config edit touches no file the stats fold sees, so the
    /// topology component is the ONLY channel that can report it. If the fold were
    /// files-only, this drift would be invisible forever.
    #[test]
    fn fingerprint_topology_component_tracks_a_depends_on_only_edit() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        let base = workspace_fingerprint(root);

        write_extension_config(root, true);
        let after = workspace_fingerprint(root);
        assert_eq!(base.files, after.files, "no scanned file moved");
        assert_ne!(base.topology, after.topology, "the dependency edge changed the topology");
    }

    /// Adding a valid, explicitly scoped extension must change the topology component.
    #[test]
    fn a_scoped_extension_changes_the_topology_component() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(root, "Configuration.xml", "<Configuration/>");
        fs::write(root.join("bsl-analyzer.toml"), "[source]\nroot = \".\"\nextensions = []\n")
            .unwrap();
        let base = workspace_fingerprint(root);

        write(root, "src/cfe/NewExt/Configuration.xml", "<Configuration/>");
        declare_scoped_extension(root, "NewExt", "src/cfe/NewExt");
        let after = workspace_fingerprint(root);
        assert_ne!(base.topology, after.topology, "the scoped extension must reshape topology");
    }

    /// The offline-edit warm start (daemon down while `dependsOn` changed): the
    /// stale cache is served, and the catch-up publish must hand its hook
    /// `topology_changed = true` — that request is what re-renders persisted
    /// search contexts built under the old topology. A files-only drift must NOT
    /// raise it.
    #[test]
    fn a_topology_only_warm_start_requests_a_whole_collection_context_refresh() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        seed_cache(root, workspace_fingerprint(root));
        write_extension_config(root, true); // offline dependsOn edit

        let requested = Arc::new(AtomicBool::new(false));
        let hook = {
            let requested = Arc::clone(&requested);
            Arc::new(move |signal: crate::graph::GraphPublishSignal| {
                if signal.topology_changed {
                    requested.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                crate::graph::GraphPublishOutcome::HANDLED
            })
                as Arc<
                    dyn Fn(crate::graph::GraphPublishSignal) -> crate::graph::GraphPublishOutcome
                        + Send
                        + Sync,
                >
        };
        let graph = GraphState::for_workspace(root.to_path_buf()).with_publish_hook(hook);
        graph.ensure_loading();
        wait_ready(&graph);

        wait_until(
            &graph,
            "the catch-up publish after a topology-only warm start to request the refresh",
            || requested.load(std::sync::atomic::Ordering::SeqCst),
        );
    }

    /// Serving a stale cache is the right trade when the workspace's FILES moved — stale
    /// answers beat "still indexing" for the minutes a rebuild takes. It is the wrong trade
    /// when the extension TOPOLOGY moved: that build resolves names against a project shape
    /// this workspace no longer has, and once adopted every later freshness check compares
    /// against the foreign topology and finds it consistent. Drop the topology check in
    /// `try_publish_stale_and_catch_up` and the foreign build is published as this
    /// workspace's answer.
    #[test]
    fn a_stale_cache_from_another_topology_is_not_published() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        seed_cache(root, workspace_fingerprint(root));
        write_extension_config(root, true); // offline dependsOn edit

        let graph = GraphState::for_workspace(root.to_path_buf());
        assert!(
            matches!(graph.try_publish_stale_and_catch_up(root), PublishAttemptOutcome::FallBack),
            "a build made under another topology is not served, however stale-tolerant we are",
        );
        assert!(
            graph.hook_debt().topology,
            "and the whole-collection context re-render is still requested",
        );
    }

    /// Child-process half of the none → auto persistence test. The first process writes a
    /// graph with the disabled help snapshot; the second process starts with auto's bundled
    /// fallback and must reject that graph for a full projection.
    #[test]
    fn platform_help_cache_probe() {
        let Ok(mode) = std::env::var("BSL_TEST_PLATFORM_HELP_CACHE_MODE") else { return };
        let root = std::path::PathBuf::from(
            std::env::var_os("BSL_TEST_PLATFORM_HELP_CACHE_ROOT").expect("test root is set"),
        );
        let help = match mode.as_str() {
            "none" => bsl_platform::PlatformHelp::missing(
                bsl_platform::PlatformHelpRequest::None,
                "test disabled source",
            ),
            "auto" => {
                bsl_platform::PlatformHelp::bundled(bsl_platform::PlatformHelpRequest::Auto, None)
            }
            _ => panic!("unknown test mode: {mode}"),
        };
        bsl_platform::install_platform_help(help).expect("first help snapshot installs");

        match mode.as_str() {
            "none" => {
                fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
                write_common_module(
                    &root,
                    "Обработчики",
                    false,
                    r#"&НаКлиенте
Процедура ПослеЗакрытия(Результат, Параметры) Экспорт
КонецПроцедуры"#,
                );
                write_common_module(
                    &root,
                    "Регистрация",
                    false,
                    r#"&НаКлиенте
Процедура Создать() Экспорт
Описание = Новый ОписаниеОповещения("ПослеЗакрытия", Обработчики);
КонецПроцедуры"#,
                );
                let fingerprint = workspace_fingerprint(&root);
                seed_cache(&root, fingerprint);
                // Make the cache stale on source files without changing project topology.
                write_common_module(
                    &root,
                    "Регистрация",
                    false,
                    r#"&НаКлиенте
Процедура Создать() Экспорт
Описание = Новый ОписаниеОповещения("ПослеЗакрытия", Обработчики);
Переменная = 1;
КонецПроцедуры"#,
                );
                let (_, edges, _, _) = dump_data(&graph_db_path(&root));
                assert!(
                    edges.iter().all(|edge| !edge.contains("Text(\"notify_ref\")")),
                    "none should preserve the no-help NotifyRef behavior: {edges:?}"
                );
            }
            "auto" => {
                let active = bsl_platform::PlatformDataInner::instance().snapshot_fingerprint();
                let none = bsl_platform::PlatformDataInner::from_help(
                    bsl_platform::PlatformHelp::missing(
                        bsl_platform::PlatformHelpRequest::None,
                        "test disabled source",
                    ),
                )
                .snapshot_fingerprint();
                assert_ne!(none, active, "auto's served facts differ from none");
                let stale_graph = GraphState::for_workspace(root.clone());
                assert!(
                    matches!(
                        stale_graph.try_publish_stale_and_catch_up(&root),
                        PublishAttemptOutcome::FallBack
                    ),
                    "the stale path must reject a none-built graph under auto"
                );
                assert!(
                    stale_graph.snapshot().is_none(),
                    "the incompatible stale graph was served"
                );

                let graph = GraphState::for_workspace(root.clone());
                assert!(
                    matches!(graph.try_publish_cached(&root, 0), PublishAttemptOutcome::FallBack),
                    "a none-built cache must not be reused by an auto snapshot"
                );

                // A source-stale cache built with the current help snapshot remains eligible.
                let compatible_root = root.join("compatible-stale");
                fs::create_dir_all(&compatible_root).unwrap();
                fs::write(compatible_root.join("Configuration.xml"), "<Configuration/>").unwrap();
                write_common_module(
                    &compatible_root,
                    "Module",
                    false,
                    "Процедура A()\nКонецПроцедуры",
                );
                seed_cache(&compatible_root, workspace_fingerprint(&compatible_root));
                write_common_module(
                    &compatible_root,
                    "Module",
                    false,
                    "Процедура A()\nПеременная = 1;\nКонецПроцедуры",
                );
                let compatible_graph = GraphState::for_workspace(compatible_root.clone());
                assert!(
                    matches!(
                        compatible_graph.try_publish_stale_and_catch_up(&compatible_root),
                        PublishAttemptOutcome::Published
                    ),
                    "a file-stale graph with a matching platform-help snapshot remains servable"
                );

                // Exercise the real graph projector after cache rejection, using exactly the
                // same source files. The newly published projection must now contain the edge.
                let out = graph_db_path(&root);
                fs::remove_file(&out).unwrap();
                let fingerprint = workspace_fingerprint(&root);
                let meta = crate::graph_db::GraphMeta {
                    revision: 8,
                    fingerprint,
                    files: 2,
                    built_at: "none-to-auto-rebuild".to_owned(),
                    publication_id: "none-to-auto-rebuild".to_owned(),
                };
                build_whole_graph(&root, &out, 1, &meta).expect("the full rebuild succeeds");
                let token = GraphDb::open(&out).unwrap().freshness_token().unwrap().1;
                assert_eq!(token.platform_help, active);
                let (_, edges, _, _) = dump_data(&out);
                assert!(
                    edges.iter().any(|edge| edge.contains("Text(\"notify_ref\")")),
                    "auto's rebuilt graph contains the notification reference: {edges:?}"
                );
            }
            _ => unreachable!(),
        }
    }

    /// A help-source switch across process restarts changes the persisted content fingerprint
    /// even when project files and extension topology are identical, so the old graph is rebuilt.
    #[test]
    fn none_to_auto_invalidates_cached_graph_across_process_restarts() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let executable = std::env::current_exe().unwrap();
        for mode in ["none", "auto"] {
            let output = std::process::Command::new(&executable)
                .arg("platform_help_cache_probe")
                .arg("--nocapture")
                .env("BSL_TEST_PLATFORM_HELP_CACHE_MODE", mode)
                .env("BSL_TEST_PLATFORM_HELP_CACHE_ROOT", root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{mode} child failed: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    /// A cached on-disk graph built under one dependency graph is dead the moment the
    /// declared topology changes, even though not one indexed file moved.
    #[test]
    fn cached_build_is_not_reused_after_a_topology_only_change() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        seed_cache(root, workspace_fingerprint(root));

        let graph = GraphState::for_workspace(root.to_path_buf());
        assert!(matches!(graph.try_publish_cached(root, 0), PublishAttemptOutcome::Published));

        write_extension_config(root, true);
        let graph = GraphState::for_workspace(root.to_path_buf());
        assert!(
            matches!(graph.try_publish_cached(root, 0), PublishAttemptOutcome::FallBack),
            "a dependsOn-only edit must invalidate the cached graph"
        );
    }

    /// A build persists a per-file fingerprint for every `.bsl` AND `.xml` file, so
    /// a later reload can classify drift granularly. `sig_hash` is NULL for now.
    #[test]
    fn build_persists_per_file_fingerprints_for_bsl_and_xml() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let bsl: i64 = conn
            .query_row("SELECT COUNT(*) FROM files WHERE path LIKE '%.bsl'", [], |r| r.get(0))
            .unwrap();
        let xml: i64 = conn
            .query_row("SELECT COUNT(*) FROM files WHERE path LIKE '%.xml'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(bsl, 2, "both common-module bodies are fingerprinted");
        assert_eq!(xml, 2, "both common-module descriptors are fingerprinted");

        // The stored fingerprints match a fresh stat-scan: an unchanged workspace
        // classifies as an empty diff.
        let project = crate::graph::ProjectSnapshot::load(root);
        let stored = read_stored_fingerprints_with_roots(&out);
        assert_eq!(stored.len(), 4);
        let diff = classify_changes_with_roots(
            &stored,
            &scan_file_stats(root),
            project.search_roots.as_ref(),
        )
        .unwrap();
        assert!(
            diff.is_empty(),
            "unchanged workspace ⇒ empty diff: {:?}",
            (&diff.added, &diff.removed, &diff.modified)
        );

        // Every `.bsl` module carries a signature hash; `.xml` descriptors stay NULL.
        let bsl_sigs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path LIKE '%.bsl' AND sig_hash IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let xml_sigs: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM files WHERE path LIKE '%.xml' AND sig_hash IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bsl_sigs, 2, "both module bodies get a signature hash");
        assert_eq!(xml_sigs, 2, "both XML descriptors carry semantic hashes");
    }

    /// The persisted signature hash is stable across a body-only edit (same method
    /// names/exports/dispatch) but changes when a signature does — the exact property
    /// the body-only fast path relies on.
    #[test]
    fn sig_hash_stable_across_body_edit_changes_on_signature_edit() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать(Знач А) Экспорт КонецФункции",
        );
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let server_sig = |out: &Path| -> i64 {
            Connection::open(out)
                .unwrap()
                .query_row(
                    "SELECT sig_hash FROM files WHERE REPLACE(path, char(92), '/') LIKE '%Сервер/Ext/Module.bsl'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };

        build_whole_graph(root, &out, 1, &meta()).expect("builds");
        let base = server_sig(&out);

        // Body-only edit: same signature including its parameter list, new body.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать(Знач А) Экспорт\nБ = А + 1; Возврат Б;\nКонецФункции",
        );
        build_whole_graph(root, &out, 1, &meta()).expect("rebuilds");
        assert_eq!(server_sig(&out), base, "a body-only edit leaves the signature hash unchanged");

        // Parameter composition changes resolution semantics even when name/export stay fixed.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать(Знач А, Б) Экспорт КонецФункции",
        );
        build_whole_graph(root, &out, 1, &meta()).expect("rebuilds");
        assert_ne!(
            server_sig(&out),
            base,
            "changing the exported parameter list reopens caller resolution"
        );

        // Signature edit: rename the function. The hash must move.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать2(Знач А) Экспорт КонецФункции",
        );
        build_whole_graph(root, &out, 1, &meta()).expect("rebuilds");
        assert_ne!(server_sig(&out), base, "renaming a method changes the signature hash");
    }

    // ---- call sites on edges ------------------------------------------------------

    /// Build the artefact for `root` and open it together with the workspace's own root
    /// table, which is what turns a recorded span into an addressable place.
    fn built_with_roots(root: &Path) -> (GraphDb, bsl_search::WorkspaceRoots) {
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let gdb = GraphDb::open(&out).expect("graph database opens and validates");
        let (roots, _rejected) = bsl_search::WorkspaceRoots::build(root, root, &[]);
        (gdb, roots)
    }

    fn asking_for_call_sites(id: &str, dir: ide::Direction) -> ide::NeighborsParams<'_> {
        ide::NeighborsParams {
            id,
            dir,
            depth: 1,
            max_nodes: 50,
            detail: ide::GraphDetail::Names,
            provenance_filter: Vec::new(),
            edge_kind_filter: Vec::new(),
            call_sites: true,
            max_call_sites: crate::tools::graph::DEFAULT_CALL_SITE_CAP,
        }
    }

    /// The text a place cuts, read back through the published UTF-16 positions — so an
    /// assertion is about the source a consumer would get, not about numbers agreeing with
    /// themselves.
    fn cut(text: &str, place: &serde_json::Value, key: &str) -> String {
        let range = &place[key];
        let index = line_index::LineIndex::new(text);
        let offset = |line: &str, ch: &str| -> usize {
            let line = range[line].as_u64().expect("a published line") as u32;
            let utf16_col = range[ch].as_u64().expect("a published character") as u32;
            let byte_col = index
                .utf16_col_to_byte_col(text, line, utf16_col)
                .expect("the published column is inside its line");
            let start = index.try_line_start(line).expect("the published line is inside the file");
            u32::from(start) as usize + byte_col as usize
        };
        text[offset("start_line", "start_character")..offset("end_line", "end_character")]
            .to_string()
    }

    /// An interceptor waits in the reverse index for the method it names, and goes back there
    /// when the method is gone. The method may be private, and its module may be one no other
    /// call reaches by name, as a form is.
    #[test]
    fn a_private_original_that_comes_and_goes_reprojects_its_interceptor() {
        let form = "Catalogs/Товары/Forms/Форма/Ext/Form/Module.bsl";
        let common = "CommonModules/Ядро/Ext/Module.bsl";
        let without = "Процедура Другая()\nКонецПроцедуры\n";
        let with = format!("{without}Процедура М()\nКонецПроцедуры\n");
        for module in [common, form] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            fs::write(
                root.join("bsl-analyzer.toml"),
                "[source]\nroot = \"cf\"\nextensions = [{ name = \"Р\", path = \"cfe\", scope = \"InfoBase\" }]\n",
            )
            .unwrap();
            for config in ["cf", "cfe"] {
                write(root, &format!("{config}/Configuration.xml"), "<Configuration/>");
                write_common_module(&root.join(config), "Ядро", true, "");
            }
            write(root, &format!("cf/{module}"), without);
            write(
                root,
                &format!("cfe/{module}"),
                "&Вместо(\"М\")\nПроцедура Р_М()\nПродолжитьВызов();\nПродолжитьВызов();\nКонецПроцедуры\n",
            );
            let meta = || crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            };
            let database = |name: &str| root.join(".build").join(name);
            fs::create_dir_all(root.join(".build")).unwrap();
            build_whole_graph(root, &database("before.db"), 1, &meta()).expect("pre build");
            let (_, edges, _, unresolved) = dump_data(&database("before.db"));
            assert!(edges.is_empty(), "{edges:?}");
            assert_eq!(unresolved.len(), 1, "{module}: the call is counted once: {unresolved:?}");

            let project = crate::graph::ProjectSnapshot::load(root);
            let original = root.join("cf").join(module).canonicalize().unwrap();
            let interceptor = root.join("cfe").join(module).canonicalize().unwrap();
            let key = original.to_string_lossy().into_owned();
            for (from, to, text) in
                [("before.db", "added.db", with.as_str()), ("added.db", "gone.db", without)]
            {
                write(root, &format!("cf/{module}"), text);
                let profiles =
                    recompute_profiles_for_test(root, std::slice::from_ref(&original)).unwrap();
                let callers = crate::graph_db::caller_delta_plan(
                    &database(from),
                    &[(key.as_str(), &profiles[&key])],
                    project.search_roots.as_ref(),
                )
                .unwrap()
                .expect("a private method keeps the update incremental");
                assert_eq!(callers, std::slice::from_ref(&interceptor), "{module}: {to}");
                let changed = [original.clone(), interceptor.clone()];
                update_bodies_for_test(root, &database(from), &database(to), &changed, 1, &meta())
                    .unwrap();
                let full = database(&format!("full-{to}"));
                build_whole_graph(root, &full, usize::MAX, &meta()).expect("full rebuild");
                assert_eq!(dump_data(&database(to)), dump_data(&full), "{module}: {to}");
            }
            assert_eq!(dump_data(&database("gone.db")), dump_data(&database("before.db")));

            let (_, edges, _, unresolved) = dump_data(&database("added.db"));
            assert!(unresolved.is_empty(), "{unresolved:?}");
            let id = if module == common {
                "method/ext/Р/common/Ядро/Р_М".to_owned()
            } else {
                format!("method/file/cfe/{module}::Р_М")
            };
            assert!(edges.iter().all(|edge| edge.contains(&id)), "{edges:?}");
            let answer = GraphDb::open(&database("added.db"))
                .unwrap()
                .neighbors(
                    &asking_for_call_sites(&id, ide::Direction::Out),
                    project.search_roots.as_ref(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(answer.edges.len(), 1, "two calls are one edge: {:?}", answer.edges);
            assert_eq!(answer.edges[0].call_sites_total, Some(2), "{:?}", answer.edges);

            // Retargeting `&Вместо("М")` to `&Вместо("Н")` on disk without rebuilding must mark
            // the stale edge to `М` as drifted rather than confirming `ПродолжитьВызов` for `М`.
            write(
                root,
                &format!("cfe/{module}"),
                "&Вместо(\"Н\")\nПроцедура Р_М()\nПродолжитьВызов();\nПродолжитьВызов();\nКонецПроцедуры\n",
            );
            let drifted = GraphDb::open(&database("added.db"))
                .unwrap()
                .neighbors(
                    &asking_for_call_sites(&id, ide::Direction::Out),
                    project.search_roots.as_ref(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(drifted.edges.len(), 1, "{:?}", drifted.edges);
            assert_eq!(
                drifted.edges[0].call_sites_unavailable,
                Some(ide::SOURCE_DRIFTED),
                "{module}: retargeted &Вместо must drift: {:?}",
                drifted.edges[0]
            );
        }
    }

    /// Empty or NUL-containing `&Вместо(...)` targets must not leak into `unresolved_calls`, and
    /// overwriting an ordinary call span with `ПродолжитьВызов()` must not confirm that edge.
    #[test]
    fn proceed_call_rejects_impossible_unresolved_names_and_unannotated_drift() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        fs::write(
            root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"cf\"\nextensions = [{ name = \"Р\", path = \"cfe\", scope = \"InfoBase\" }]\n",
        )
        .unwrap();
        for config in ["cf", "cfe"] {
            write(root, &format!("{config}/Configuration.xml"), "<Configuration/>");
        }
        write_common_module(
            &root.join("cf"),
            "Цель",
            true,
            "Процедура ДлинноеИмя1() Экспорт\nКонецПроцедуры\n",
        );
        write_common_module(
            &root.join("cf"),
            "ProceedWithCall",
            true,
            "Процедура Считать() Экспорт\nКонецПроцедуры\n",
        );
        write_common_module(
            &root.join("cf"),
            "Вызывающий",
            true,
            "Процедура П()\nЦель.ДлинноеИмя1();\nКонецПроцедуры\n\
             Процедура ОбычныйМодуль()\nProceedWithCall.Считать();\nКонецПроцедуры\n",
        );
        write_common_module(
            &root.join("cf"),
            "Ядро",
            true,
            "Процедура Цель(Цель) Экспорт\nКонецПроцедуры\n\
             Процедура ДлинноеИмя1() Экспорт\nКонецПроцедуры\n",
        );
        write_common_module(
            &root.join("cfe"),
            "Вызывающий",
            true,
            "&Вместо(\"\")\nПроцедура Пустой()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"А\0Б\")\nПроцедура СНулём()\nПродолжитьВызов();\nКонецПроцедуры\n",
        );
        write_common_module(
            &root.join("cfe"),
            "Ядро",
            true,
            "&Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Перехват()\nЦель.ДлинноеИмя1();\nКонецПроцедуры\n\
             &Вместо(\"Цель\")\nПроцедура Расш_Аргумент(Цель)\nПродолжитьВызов // вызов\n(Цель);\nКонецПроцедуры\n\
             &Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Коммент()\n    ПродолжитьВызов();\nКонецПроцедуры\n\
             \x20\x20&Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_БезАннотации()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Живой()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"Цель\")\nПроцедура Расш_Оборван(Цель)\nПродолжитьВызов // вызов\n(Цель);\nКонецПроцедуры\n",
        );

        assert_eq!(
            "Цель.ДлинноеИмя1()".len(),
            "ПродолжитьВызов()".len(),
            "replacement must keep exact byte offsets"
        );
        assert_eq!("Цель".len(), "Иное".len(), "target rename must keep exact byte offsets");

        let db_path = root.join(".build/graph.db");
        fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        build_whole_graph(root, &db_path, 1, &meta).expect("build");
        let (_, _, _, unresolved) = dump_data(&db_path);
        assert!(unresolved.is_empty(), "empty/NUL &Вместо targets must be skipped: {unresolved:?}");

        // Overwrite `Цель.ДлинноеИмя1()` with `ПродолжитьВызов()` of the exact same byte length
        // in an ordinary non-interceptor method: call_sites must report source_drifted.
        write_common_module(
            &root.join("cf"),
            "Вызывающий",
            true,
            "Процедура П()\nПродолжитьВызов();\nКонецПроцедуры\n\
             Процедура ОбычныйМодуль()\nProceedWithCall.Считать();\nКонецПроцедуры\n",
        );
        // Same-byte drift inside an `&Вместо` extension module:
        // 1) `Расш_Перехват`: ordinary call to another base module (`Цель.ДлинноеИмя1()`) replaced
        //    with `ПродолжитьВызов()` of identical byte length -> must NOT confirm stale edge to `Цель`;
        // 2) `Расш_Аргумент`: `&Вместо("Цель")` renamed to `&Вместо("Иное")` while argument `Цель`
        //    remains inside `ПродолжитьВызов // вызов\n(Цель)` -> must drift;
        // 3) `Расш_Коммент`: `    ПродолжитьВызов();` commented out as `//  ПродолжитьВызов();`
        //    keeping identical byte offsets -> must drift;
        // 4) `Расш_БезАннотации`: `  &Вместо(...)` commented out before `src_start` as
        //    `//&Вместо(...)` keeping identical byte offsets -> must drift.
        write_common_module(
            &root.join("cfe"),
            "Ядро",
            true,
            "&Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Перехват()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"Иное\")\nПроцедура Расш_Аргумент(Цель)\nПродолжитьВызов // вызов\n(Цель);\nКонецПроцедуры\n\
             &Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Коммент()\n//  ПродолжитьВызов();\nКонецПроцедуры\n\
             //&Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_БезАннотации()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"ДлинноеИмя1\")\nПроцедура Расш_Живой()\nПродолжитьВызов();\nКонецПроцедуры\n\
             &Вместо(\"Иное\")\nПроцедура Расш_Оборван(Цель)\nПродолжитьВызов // Цель метода\n(Цель);\nКонецПроцедуры\n",
        );
        let project = crate::graph::ProjectSnapshot::load(root);
        let db = GraphDb::open(&db_path).unwrap();
        let assert_drifted = |method_id: &str, why: &str| {
            let answer = db
                .neighbors(
                    &asking_for_call_sites(method_id, ide::Direction::Out),
                    project.search_roots.as_ref(),
                )
                .unwrap()
                .unwrap();
            assert_eq!(answer.edges.len(), 1, "{why}: {:?}", answer.edges);
            assert_eq!(
                answer.edges[0].call_sites_unavailable,
                Some(ide::SOURCE_DRIFTED),
                "{why}: {:?}",
                answer.edges[0]
            );
        };
        assert_drifted(
            "method/common/Вызывающий/П",
            "ordinary call overwritten with same-byte ПродолжитьВызов must drift",
        );
        assert_drifted(
            "method/ext/Р/common/Ядро/Расш_Перехват",
            "call to another base module overwritten with same-byte ПродолжитьВызов must drift",
        );
        assert_drifted(
            "method/ext/Р/common/Ядро/Расш_Аргумент",
            "&Вместо target rename must drift even with comment between ПродолжитьВызов and (arg)",
        );
        assert_drifted(
            "method/ext/Р/common/Ядро/Расш_Оборван",
            "truncated ПродолжитьВызов prefix with old target name inside comment must drift",
        );
        assert_drifted(
            "method/ext/Р/common/Ядро/Расш_Коммент",
            "commented-out ПродолжитьВызов at identical byte offsets must drift",
        );
        assert_drifted(
            "method/ext/Р/common/Ядро/Расш_БезАннотации",
            "commenting out &Вместо before src_start at identical byte offsets must drift",
        );
        let live = db
            .neighbors(
                &asking_for_call_sites("method/ext/Р/common/Ядро/Расш_Живой", ide::Direction::Out),
                project.search_roots.as_ref(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(live.edges.len(), 1, "{:?}", live.edges);
        assert!(
            live.edges[0].call_sites_unavailable.is_none(),
            "unchanged &Вместо ПродолжитьВызов must stay confirmed: {:?}",
            live.edges[0]
        );
        assert_eq!(live.edges[0].call_sites_total, Some(1));

        // A qualified call on a common module literally named `ProceedWithCall` is an ordinary
        // call, NOT a bare `ПродолжитьВызов(...)` call, so its call site must stay confirmed.
        let qualified = db
            .neighbors(
                &asking_for_call_sites(
                    "method/common/Вызывающий/ОбычныйМодуль",
                    ide::Direction::Out,
                ),
                project.search_roots.as_ref(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(qualified.edges.len(), 1, "{:?}", qualified.edges);
        assert!(
            qualified.edges[0].call_sites_unavailable.is_none(),
            "qualified ProceedWithCall.Считать() must stay confirmed: {:?}",
            qualified.edges[0]
        );
        assert_eq!(qualified.edges[0].call_sites_total, Some(1));

        // Inverted declaration bounds in a corrupted SQLite row must report source_drifted
        // rather than panicking when building `TextRange`.
        drop(db);
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute(
                "UPDATE nodes SET src_start = 2, src_end = 1 WHERE id = 'method/ext/Р/common/Ядро/Расш_Живой'",
                [],
            )
            .unwrap();
        let db = GraphDb::open(&db_path).unwrap();
        let corrupted = db
            .neighbors(
                &asking_for_call_sites("method/ext/Р/common/Ядро/Расш_Живой", ide::Direction::Out),
                project.search_roots.as_ref(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(corrupted.edges.len(), 1, "{:?}", corrupted.edges);
        assert_eq!(
            corrupted.edges[0].call_sites_unavailable,
            Some(ide::SOURCE_DRIFTED),
            "inverted src_start/src_end must report source_drifted without panicking: {:?}",
            corrupted.edges[0]
        );
    }

    /// Two calls to one method from one body are ONE edge with TWO places, and each place
    /// cuts the call it stands for.
    ///
    /// The positive control is the second caller: it calls once, so a projection that
    /// reported a fixed number of places, or one that lost the multiplicity by deduplicating
    /// rows, would disagree with one of the two edges in the same answer.
    #[test]
    fn an_edge_carries_one_place_per_call_and_each_place_cuts_that_call() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_common_module(
            root,
            "Сервер",
            true,
            "&НаСервере\nФункция Считать() Экспорт КонецФункции",
        );
        write_common_module(
            root,
            "Дважды",
            true,
            "&НаСервере\nПроцедура Оба() Экспорт\nСервер.Считать();\nСервер.Считать();\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Однажды",
            true,
            "&НаСервере\nПроцедура Раз() Экспорт\nСервер.Считать();\nКонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let params = asking_for_call_sites("method/common/Сервер/Считать", ide::Direction::In);
        let result = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();

        let by_caller = |module: &str| {
            result
                .edges
                .iter()
                .find(|e| e.from.as_deref() == Some(module))
                .unwrap_or_else(|| panic!("an edge from {module}: {:?}", result.edges))
        };
        let twice = by_caller("method/common/Дважды/Оба");
        let once = by_caller("method/common/Однажды/Раз");

        assert_eq!(twice.call_sites_total, Some(2), "two calls, two recorded places");
        assert_eq!(once.call_sites_total, Some(1), "the control caller calls once");
        assert!(twice.call_sites_unavailable.is_none() && once.call_sites_unavailable.is_none());

        let places = twice.call_sites.as_ref().expect("places");
        assert_eq!(places.len(), 2);
        assert!(!twice.call_sites_truncated, "nothing was cut, so nothing may claim it was");

        let text = fs::read_to_string(root.join("CommonModules/Дважды/Ext/Module.bsl")).unwrap();
        for place in places {
            // The first thing the task asks for is that this be the SAME object the other
            // tools publish. Nothing else here would notice a place that quietly grew its
            // own shape, so the contract's own type is what accepts it — `deny_unknown_fields`
            // included.
            let parsed: crate::tools::location::WireLocation =
                serde_json::from_value(place.clone()).unwrap_or_else(|e| {
                    panic!("a call site is a location contract v1 place: {e}: {place}")
                });
            assert!(parsed.range.is_some() && parsed.enclosing_range.is_some());

            assert_eq!(place["path"], "CommonModules/Дважды/Ext/Module.bsl");
            assert_eq!(place["root_id"], "");
            assert_eq!(place["position_encoding"], "utf-16");
            assert_eq!(place["schema_version"], "1");
            assert_eq!(cut(&text, place, "range"), "Сервер.Считать()");
            let enclosing = cut(&text, place, "enclosing_range");
            assert!(
                enclosing.contains("Процедура Оба()") && enclosing.ends_with("КонецПроцедуры"),
                "the enclosing range is the whole calling declaration, got {enclosing:?}"
            );
            assert!(
                enclosing.contains(&cut(&text, place, "range")),
                "the enclosing range contains the call it encloses"
            );
        }
        // Ordered by position, not by whatever order the store walked the rows in.
        let first = &places[0]["range"];
        let second = &places[1]["range"];
        assert!(
            first["start_line"].as_u64() < second["start_line"].as_u64(),
            "places are ordered by position: {places:?}"
        );
    }

    /// An edge nobody asked about carries no `call_site*` key at all — which is what makes
    /// "no place" a different answer from "not asked".
    ///
    /// Both halves run over the SAME artefact and the same edge, so the difference is the
    /// request and nothing else.
    #[test]
    fn an_edge_not_asked_about_is_silent_and_an_edge_without_a_place_names_why() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_common_module(
            root,
            "Читатель",
            true,
            "&НаСервере\nПроцедура Читать() Экспорт\nЗапрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let id = "method/common/Читатель/Читать";

        let mut silent = asking_for_call_sites(id, ide::Direction::Out);
        silent.call_sites = false;
        let unasked = gdb.neighbors(&silent, Some(&roots)).unwrap().unwrap();
        let quiet = unasked.edges.first().expect("the query read is an edge");
        assert_eq!(quiet.kind, "query_ref");
        assert!(
            quiet.call_sites.is_none()
                && quiet.call_sites_total.is_none()
                && quiet.call_sites_unavailable.is_none()
                && !quiet.call_sites_truncated,
            "an unasked edge says nothing about places: {quiet:?}"
        );

        let asked = gdb
            .neighbors(&asking_for_call_sites(id, ide::Direction::Out), Some(&roots))
            .unwrap()
            .unwrap();
        let named = asked.edges.first().expect("the same edge");
        assert_eq!(named.kind, "query_ref");
        // The read IS written in the module; this build keeps no span for it. Saying
        // `no_call_site` here would teach the consumer to stop expecting one.
        assert_eq!(named.call_sites_unavailable, Some(ide::CALL_SITE_NOT_RECORDED));
        assert!(named.call_sites.is_none() && named.call_sites_total.is_none());
    }

    /// A structural edge — one derived from metadata rather than from code — says there is
    /// no call site at all, and says it with the other code.
    #[test]
    fn a_metadata_derived_edge_says_it_has_no_call_site() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form(
            root,
            "Номенклатура",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nКонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let params =
            asking_for_call_sites("form/Catalog/Номенклатура/ФормаЭлемента", ide::Direction::Out);
        let result = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();

        let contains: Vec<_> = result.edges.iter().filter(|e| e.kind == "contains").collect();
        assert!(!contains.is_empty(), "a form contains its items: {:?}", result.edges);
        for edge in contains {
            assert_eq!(edge.call_sites_unavailable, Some(ide::NO_CALL_SITE));
            assert!(edge.call_sites.is_none());
        }
    }

    /// A file that moved under ONE of an edge's recorded spans takes the whole list with it.
    ///
    /// The positive control is the same artefact answering before the edit: without it the
    /// test could not tell "the drift was caught" from "this edge never had places". The
    /// edit is chosen so the FIRST span still lands on its call — a per-span drop would
    /// leave one place and a `call_sites_total` of two, which reads as an undeclared
    /// truncation, and that is the answer this rule exists to forbid.
    #[test]
    fn one_drifted_span_takes_the_whole_place_list_with_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_common_module(
            root,
            "Сервер",
            true,
            "&НаСервере\nФункция Считать() Экспорт КонецФункции",
        );
        let module = "CommonModules/Дважды/Ext/Module.bsl";
        write_common_module(
            root,
            "Дважды",
            true,
            "&НаСервере\nПроцедура Оба() Экспорт\nСервер.Считать();\nСервер.Считать();\nКонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let params = asking_for_call_sites("method/common/Сервер/Считать", ide::Direction::In);

        let before = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();
        let edge = before.edges.first().expect("one caller");
        assert_eq!(edge.call_sites.as_ref().map(Vec::len), Some(2), "the control: both places");

        // Rewrite only the SECOND call. Everything before it keeps its offsets, so span one
        // still cuts its call and span two now cuts something else.
        write(
            root,
            module,
            "&НаСервере\nПроцедура Оба() Экспорт\nСервер.Считать();\nСервер.Иное();\nКонецПроцедуры",
        );

        let after = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();
        let edge = after.edges.first().expect("the edge is still in the artefact");
        assert_eq!(edge.call_sites_unavailable, Some(ide::SOURCE_DRIFTED));
        assert!(
            edge.call_sites.is_none() && edge.call_sites_total.is_none(),
            "a drifted edge publishes no partial list: {edge:?}"
        );
    }

    /// The cap shortens the shown list and says so; `call_sites_total` keeps counting what
    /// the artefact records, so the two numbers stay comparable.
    ///
    /// The positive control is the same graph served with a cap above the number of places:
    /// an implementation that counted `total` after truncating, or that trimmed silently,
    /// passes every other gate here and fails this pair.
    #[test]
    fn a_capped_place_list_is_declared_and_still_counts_what_it_did_not_show() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_common_module(
            root,
            "Сервер",
            true,
            "&НаСервере\nФункция Считать() Экспорт КонецФункции",
        );
        let calls = "Сервер.Считать();\n".repeat(5);
        write_common_module(
            root,
            "Пять",
            true,
            &format!("&НаСервере\nПроцедура Много() Экспорт\n{calls}КонецПроцедуры"),
        );

        let (gdb, roots) = built_with_roots(root);
        let mut params = asking_for_call_sites("method/common/Сервер/Считать", ide::Direction::In);

        params.max_call_sites = 2;
        let (capped, completeness) =
            crate::tools::graph::neighbors(&gdb, &params, 6000, Some(&roots));
        let edge = &capped["edges"][0];
        assert_eq!(edge["call_sites"].as_array().map(Vec::len), Some(2), "the cap shortened it");
        assert_eq!(edge["call_sites_total"], 5, "the total counts what the artefact records");
        assert_eq!(edge["call_sites_truncated"], true);
        let reasons = completeness.to_value();
        assert!(
            reasons["reasons"].as_array().unwrap().iter().any(|r| r["code"] == "result_cap"
                && r["detail"].as_str().unwrap().contains("call sites")),
            "the cap is named in the envelope: {reasons}"
        );

        params.max_call_sites = 10;
        let (whole, completeness) =
            crate::tools::graph::neighbors(&gdb, &params, 6000, Some(&roots));
        let edge = &whole["edges"][0];
        assert_eq!(edge["call_sites"].as_array().map(Vec::len), Some(5));
        assert_eq!(edge["call_sites_total"], 5);
        assert!(edge.get("call_sites_truncated").is_none(), "nothing was cut: {edge}");
        assert!(
            completeness.is_complete(),
            "an uncut answer is complete: {}",
            completeness.to_value()
        );
    }

    #[test]
    fn a_cross_batch_callback_registration_resolves_its_external_handler() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(
            root,
            "Обработчики",
            false,
            "&НаКлиенте\nПроцедура ПослеЗакрытия(Результат, Параметры) Экспорт\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Регистрация",
            false,
            "&НаКлиенте\nПроцедура Создать() Экспорт\n\
             Описание = Новый ОписаниеОповещения(\"ПослеЗакрытия\", Обработчики);\n\
             КонецПроцедуры",
        );

        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        assert_eq!(universe.files.len(), 2, "the stand has exactly two BSL modules");
        let out = root.join(".build/cross-batch-callback.db");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        crate::graph_db::build_graph_database(
            &project,
            &universe,
            &out,
            stdx::batch::BatchBudget::files(1),
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_owned(),
                publication_id: "cross-batch-callback".to_owned(),
            },
        )
        .expect("the callback registration builds in a separate batch from its target");

        let (_, edges, _, _) = dump_data(&out);
        assert!(
            edges.iter().any(|edge| {
                edge.contains("method/common/Регистрация/Создать")
                    && edge.contains("method/common/Обработчики/ПослеЗакрытия")
                    && edge.contains("Text(\"notify_ref\")")
            }),
            "the actual callback registration resolves its cross-batch handler: {edges:?}",
        );
    }

    /// Every edge kind a body produces has a recorded span, so none of them may answer
    /// `no_call_site` — and none may answer `source_drifted` on a freshly built artefact.
    ///
    /// The kinds here are the ones whose `EdgeKind` is assigned during RESOLUTION rather
    /// than during extraction: a rule that decided "has a place" by kind would send exactly
    /// these to "there is no place, and there never will be" while their spans sat in the
    /// artefact. `source_drifted` is asserted absent because a name check that no legitimate
    /// call satisfies would degrade this whole class into a false drift, silently.
    #[test]
    fn every_body_derived_edge_kind_publishes_its_place_on_a_fresh_build() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_common_module(
            root,
            "Обработчики",
            false,
            "&НаКлиенте\nПроцедура ПослеЗакрытия(Результат, Параметры) Экспорт\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Трогает",
            false,
            "&НаКлиенте\n\
             Процедура Всё() Экспорт\n\
             Справочники.Номенклатура.СоздатьЭлемент();\n\
             Справочники.Номенклатура.НайтиПоКоду();\n\
             Оповещение = Новый ОписаниеОповещения(\"ПослеЗакрытия\", Обработчики);\n\
             КонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let params = asking_for_call_sites("method/common/Трогает/Всё", ide::Direction::Out);
        let result = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();

        let body_derived: Vec<_> = result
            .edges
            .iter()
            .filter(|e| matches!(e.kind, "manager_creates" | "manager_access" | "notify_ref"))
            .collect();
        assert_eq!(
            body_derived.len(),
            3,
            "one edge of each body-derived kind under test: {:?}",
            result.edges
        );
        let text = fs::read_to_string(root.join("CommonModules/Трогает/Ext/Module.bsl")).unwrap();
        for edge in body_derived {
            assert!(
                edge.call_sites_unavailable.is_none(),
                "{} has a recorded span, so it may not name an absence ({:?})",
                edge.kind,
                edge.call_sites_unavailable
            );
            let places = edge.call_sites.as_ref().expect("places");
            assert_eq!(places.len(), 1, "{} is written once", edge.kind);
            let call = cut(&text, &places[0], "range");
            assert!(
                call.contains('(') && call.ends_with(')'),
                "{} cuts its call expression, got {call:?}",
                edge.kind
            );
        }
    }

    /// A span that slid onto a call to a DIFFERENT method whose name merely CONTAINS the
    /// old one is drift, not a confirmation.
    ///
    /// This is the class a substring check cannot see: `Считать` sits inside `СчитатьИное`,
    /// so the moved span certifies itself and the published place cuts someone else's call.
    /// The neighbouring test only covers the name disappearing outright, which every
    /// weakening of this check still catches — so without this one the check is graded on
    /// the input it cannot fail.
    #[test]
    fn a_span_that_slid_onto_a_longer_name_is_drift_and_not_a_confirmation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_common_module(
            root,
            "Сервер",
            true,
            "&НаСервере\nФункция Считать() Экспорт КонецФункции\n\
             &НаСервере\nФункция СчитатьИное() Экспорт КонецФункции",
        );
        let module = "CommonModules/Дважды/Ext/Module.bsl";
        write_common_module(
            root,
            "Дважды",
            true,
            "&НаСервере\nПроцедура Оба() Экспорт\nСервер.Считать();\nСервер.Считать();\nКонецПроцедуры",
        );

        let (gdb, roots) = built_with_roots(root);
        let params = asking_for_call_sites("method/common/Сервер/Считать", ide::Direction::In);

        let before = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();
        assert_eq!(
            before.edges.first().and_then(|e| e.call_sites.as_ref()).map(Vec::len),
            Some(2),
            "the control: the unedited file confirms both spans"
        );

        // Only the second call changes, and it changes into a name that CONTAINS the old
        // one — so the moved span still reads `Считать` as a prefix.
        write(
            root,
            module,
            "&НаСервере\nПроцедура Оба() Экспорт\nСервер.Считать();\nСервер.СчитатьИное();\nКонецПроцедуры",
        );

        let after = gdb.neighbors(&params, Some(&roots)).unwrap().unwrap();
        let edge = after.edges.first().expect("the edge is still in the artefact");
        assert_eq!(
            edge.call_sites_unavailable,
            Some(ide::SOURCE_DRIFTED),
            "a span reading another method's name is not a confirmed place: {edge:?}"
        );
        assert!(edge.call_sites.is_none(), "and it publishes nothing: {edge:?}");
    }

    fn write_catalog(root: &Path, name: &str, id: u8) {
        write(
            root,
            &format!("Catalogs/{name}.xml"),
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-0000000000{id:02}">
        <Properties><Name>{name}</Name><CodeLength>9</CodeLength></Properties>
    </Catalog>
</MetaDataObject>"#
            ),
        );
    }

    /// A catalog with one top-level attribute (`ИНН`) and a tabular section (`Товары`)
    /// carrying one column (`Цена`) — exercises the metadata-catalog pass:
    /// `mdo -> attribute`, `mdo -> tabular_section`, `tabular_section -> attribute`.
    fn write_catalog_with_attributes(root: &Path, name: &str, id: u8) {
        write(
            root,
            &format!("Catalogs/{name}.xml"),
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-0000000000{id:02}">
        <Properties><Name>{name}</Name><CodeLength>9</CodeLength></Properties>
        <ChildObjects>
            <Attribute uuid="00000000-0000-0000-0000-0000000010{id:02}">
                <Properties><Name>ИНН</Name><Type><Type>xs:string</Type></Type></Properties>
            </Attribute>
            <TabularSection uuid="00000000-0000-0000-0000-0000000020{id:02}">
                <Properties><Name>Товары</Name></Properties>
                <ChildObjects>
                    <Attribute uuid="00000000-0000-0000-0000-0000000030{id:02}">
                        <Properties><Name>Цена</Name><Type><Type>xs:string</Type></Type></Properties>
                    </Attribute>
                </ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Catalog>
</MetaDataObject>"#
            ),
        );
    }

    /// Write a managed form for catalog `obj`: the `Ext/Form.xml` (two named input
    /// fields) plus the form module `Ext/Form/Module.bsl`. `module_metadata.form` is
    /// loaded from the XML by path, so the form pass sees the two elements.
    fn write_catalog_form(root: &Path, obj: &str, form: &str, module_body: &str) {
        let base = format!("Catalogs/{obj}/Forms/{form}/Ext");
        write(
            root,
            &format!("{base}/Form.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <InputField name="ПолеКод" id="1"><DataPath>Объект.Код</DataPath></InputField>
        <InputField name="ПолеНаименование" id="2"><DataPath>Объект.Наименование</DataPath></InputField>
    </ChildItems>
</Form>"#,
        );
        write(root, &format!("{base}/Form/Module.bsl"), module_body);
    }

    /// A form with a nested group (`Группа` → `ПолеВложенное`), a root field, and two
    /// form attributes — exercises the `form_item → form_item` hierarchy and the
    /// `form → form_attribute` edges.
    fn write_catalog_form_rich(root: &Path, obj: &str, form: &str, module_body: &str) {
        let base = format!("Catalogs/{obj}/Forms/{form}/Ext");
        write(
            root,
            &format!("{base}/Form.xml"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10">
    <ChildItems>
        <InputField name="ПолеКод" id="1"><DataPath>Объект.Код</DataPath></InputField>
        <UsualGroup name="Группа" id="10">
            <ChildItems>
                <InputField name="ПолеВложенное" id="11"><DataPath>Объект.Наименование</DataPath></InputField>
            </ChildItems>
        </UsualGroup>
    </ChildItems>
    <Attributes>
        <Attribute name="Объект"/>
        <Attribute name="СписокЗначений"/>
    </Attributes>
</Form>"#,
        );
        write(root, &format!("{base}/Form/Module.bsl"), module_body);
    }

    /// A form for object `obj` whose main attribute `Объект` is typed
    /// `CatalogObject.{obj}` (a `Ref`), with UI fields bound to: a real object
    /// attribute (`Объект.ИНН`), a tabular-section column (`Объект.Товары.Цена`), a
    /// platform standard attribute (`Объект.Код` — must NOT link, excluded from the
    /// catalog), and a broken path (`~Объект.Нет` — must be skipped). Exercises the
    /// `data_binding` cross-links. Pair with `write_catalog_with_attributes(obj)`.
    fn write_catalog_form_databinding(root: &Path, obj: &str, form: &str, module_body: &str) {
        let base = format!("Catalogs/{obj}/Forms/{form}/Ext");
        write(
            root,
            &format!("{base}/Form.xml"),
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10">
    <ChildItems>
        <InputField name="ПолеИНН" id="1"><DataPath>Объект.ИНН</DataPath></InputField>
        <InputField name="ПолеЦена" id="2"><DataPath>Объект.Товары.Цена</DataPath></InputField>
        <InputField name="ПолеКод" id="3"><DataPath>Объект.Код</DataPath></InputField>
        <InputField name="ПолеБитый" id="4"><DataPath>~Объект.Нет</DataPath></InputField>
        <InputField name="ПолеГлубокий" id="5"><DataPath>Объект.Товары.Цена.Лишнее</DataPath></InputField>
        <InputField name="ПолеПрочее" id="6"><DataPath>Прочее.Что</DataPath></InputField>
    </ChildItems>
    <Attributes>
        <Attribute name="Объект">
            <Type><v8:Type>cfg:CatalogObject.{obj}</v8:Type></Type>
            <MainAttribute>true</MainAttribute>
        </Attribute>
        <Attribute name="Прочее">
            <Type><v8:Type>xs:string</v8:Type></Type>
        </Attribute>
    </Attributes>
</Form>"#
            ),
        );
        write(root, &format!("{base}/Form/Module.bsl"), module_body);
    }

    /// Dump the data tables in a stable order so two databases can be compared for
    /// logical (byte-identical) equality independent of physical row order. Returns
    /// `(nodes, edges, in_degree, unresolved_calls)`.
    fn dump_data(path: &Path) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
        let conn = Connection::open(path).unwrap();
        let collect = |sql: &str, cols: usize| -> Vec<String> {
            let mut stmt = conn.prepare(sql).unwrap();
            let rows = stmt
                .query_map([], |r| {
                    let mut parts = Vec::with_capacity(cols);
                    for i in 0..cols {
                        parts
                            .push(r.get::<_, rusqlite::types::Value>(i).map(|v| format!("{v:?}"))?);
                    }
                    Ok(parts.join("|"))
                })
                .unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        let nodes = collect(
            "SELECT id, kind, name, qualified, module, file_root_id, file_path, name_offset, \
             sig_end, src_start, src_end, dispatch, is_export, addressable \
             FROM nodes ORDER BY id",
            14,
        );
        let edges = collect(
            "SELECT from_id, to_id, kind, provenance, crosses FROM edges \
             ORDER BY from_id, to_id, kind, provenance, crosses",
            5,
        );
        let in_degree = collect("SELECT id, degree FROM in_degree ORDER BY id", 2);
        let unresolved = collect(
            "SELECT target_scope, method_lower, caller_root_id, caller_path FROM unresolved_calls \
             ORDER BY target_scope, method_lower, caller_root_id, caller_path",
            4,
        );
        (nodes, edges, in_degree, unresolved)
    }

    /// The body-only fast path must produce a database byte-identical to a full
    /// rebuild of the edited tree: same nodes (incl. aux GC of an orphaned object),
    /// edges, in-degree, and meta counts. The edit changes a module's edge set (drops
    /// a manager-create that orphans one catalog, adds a query to another already
    /// referenced elsewhere) without touching any signature.
    #[test]
    fn incremental_update_matches_full_rebuild() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog(root, "Контрагенты", 2);
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nБета.ШагБ();\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт\nСправочники.Контрагенты.СоздатьЭлемент();\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Body-only edit of Бета: same signature `Процедура ШагБ() Экспорт`. Drops the
        // Контрагенты manager-create (orphaning that catalog's Mdo node) and adds a
        // query to Номенклатура (already referenced by Альфа → existing spelling).
        write(
            root,
            "CommonModules/Бета/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагБ() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Наименование ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        let changed = vec![root.join("CommonModules/Бета/Ext/Module.bsl").canonicalize().unwrap()];

        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("incremental update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild of edited tree");

        let (inc_nodes, inc_edges, inc_indeg, inc_unres) = dump_data(&db_inc);
        let (full_nodes, full_edges, full_indeg, full_unres) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes (incl. orphan-GC) must match a full rebuild");
        assert_eq!(inc_edges, full_edges, "edges must match a full rebuild");
        assert_eq!(inc_indeg, full_indeg, "in-degree must match a full rebuild");
        assert_eq!(inc_unres, full_unres, "unresolved_calls must match a full rebuild");

        // The orphaned Контрагенты Mdo node is gone in both.
        assert!(
            !inc_nodes.iter().any(|n| n.contains("mdo/Catalog/Контрагенты")),
            "orphaned Контрагенты Mdo node GC'd: {inc_nodes:?}"
        );

        let meta_count = |path: &Path, key: &str| -> String {
            Connection::open(path)
                .unwrap()
                .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(meta_count(&db_inc, "nodes"), meta_count(&db_full, "nodes"), "meta node count");
        assert_eq!(meta_count(&db_inc, "edges"), meta_count(&db_full, "edges"), "meta edge count");
    }

    /// The full build's form pass emits `form`/`form_item` nodes and `contains`
    /// edges (`mdo → form`, `form → form_item`) into SQLite, and the SQL serving path
    /// counts and resolves them (case-insensitively, localized type accepted).
    #[test]
    fn sqlite_build_includes_form_nodes_and_contains_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form(
            root,
            "Номенклатура",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nКонецПроцедуры",
        );

        let (_, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let count = |sql: &str| -> usize {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize
        };
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='form'"), 1);
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='form_item'"), 2);
        // mdo → form containment.
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM edges WHERE kind='contains' \
                 AND from_id='mdo/Catalog/Номенклатура' \
                 AND to_id='form/Catalog/Номенклатура/ФормаЭлемента'"
            ),
            1,
            "mdo → form contains edge"
        );
        // form → form_item containment (one per declared element).
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM edges WHERE kind='contains' \
                 AND from_id='form/Catalog/Номенклатура/ФормаЭлемента'"
            ),
            2,
            "form → form_item contains edges"
        );

        let gdb = GraphDb::open(&out).expect("graph database opens");
        let overview = gdb.overview(10, None).unwrap();
        assert_eq!(overview.forms, 1);
        assert_eq!(overview.form_items, 2);

        // Form node resolves with a localized type segment and mixed casing.
        let node = gdb
            .node("form/Справочник/номенклатура/ФОРМАЭЛЕМЕНТА", ide::GraphDetail::Names, None)
            .unwrap()
            .expect("form node resolves case-insensitively");
        assert_eq!(node.node.id, "form/Catalog/Номенклатура/ФормаЭлемента");
        assert_eq!(node.node.kind, "form");
    }

    /// A body-only edit to a form module's `.bsl` must leave the form's structural
    /// nodes/edges byte-identical to a full rebuild: form structure comes from form
    /// XML, not the body, and the incremental reprojection never re-derives it.
    #[test]
    fn incremental_body_edit_preserves_form_nodes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form(
            root,
            "Номенклатура",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"a\");\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Body-only edit of the form module: same handler signature, different body.
        let module_rel = "Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(
            root,
            module_rel,
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"b\");\nКонецПроцедуры",
        );
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];

        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("incremental update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");

        let (inc_nodes, inc_edges, inc_indeg, inc_unres) = dump_data(&db_inc);
        let (full_nodes, full_edges, full_indeg, full_unres) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes (incl. form/form_item) must match a full rebuild");
        assert_eq!(inc_edges, full_edges, "edges (incl. contains) must match a full rebuild");
        assert_eq!(inc_indeg, full_indeg, "in-degree must match a full rebuild");
        assert_eq!(inc_unres, full_unres, "unresolved_calls must match a full rebuild");

        // The form structure survived the body edit in the incremental path.
        assert!(
            inc_nodes.iter().any(|n| n.contains("form/Catalog/Номенклатура/ФормаЭлемента")),
            "form node preserved: {inc_nodes:?}"
        );
        assert_eq!(
            inc_edges.iter().filter(|e| e.contains("contains")).count(),
            3,
            "1 mdo→form + 2 form→form_item contains edges preserved: {inc_edges:?}"
        );
    }

    /// Form-item group hierarchy (`FormElement.parent_id`) and `Form.attributes`
    /// become graph structure: a nested element hangs off its parent group, root
    /// elements off the form, and each form attribute off the form.
    #[test]
    fn sqlite_build_models_form_hierarchy_and_attributes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form_rich(
            root,
            "Номенклатура",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nКонецПроцедуры",
        );

        let (_, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let count = |sql: &str| -> usize {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize
        };
        let edge = |from: &str, to: &str| -> usize {
            count(&format!(
                "SELECT COUNT(*) FROM edges WHERE kind='contains' \
                 AND from_id='{from}' AND to_id='{to}'"
            ))
        };
        let form = "form/Catalog/Номенклатура/ФормаЭлемента";
        let item = |name: &str| format!("form_item/Catalog/Номенклатура/ФормаЭлемента/{name}");

        // 3 UI elements, 2 form attributes.
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='form_item'"), 3);
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='form_attribute'"), 2);

        // Roots hang off the form; the nested field hangs off its group, NOT the form.
        assert_eq!(edge(form, &item("ПолеКод")), 1, "root field → form");
        assert_eq!(edge(form, &item("Группа")), 1, "group → form");
        assert_eq!(edge(form, &item("ПолеВложенное")), 0, "nested field is NOT a form root");
        assert_eq!(
            edge(&item("Группа"), &item("ПолеВложенное")),
            1,
            "nested field → its parent group"
        );

        // Each form attribute hangs off the form.
        assert_eq!(
            edge(form, "form_attr/Catalog/Номенклатура/ФормаЭлемента/Объект"),
            1,
            "form → form_attribute Объект"
        );
        assert_eq!(
            edge(form, "form_attr/Catalog/Номенклатура/ФормаЭлемента/СписокЗначений"),
            1,
            "form → form_attribute СписокЗначений"
        );

        let gdb = GraphDb::open(&out).expect("graph database opens");
        assert_eq!(gdb.overview(10, None).unwrap().form_attributes, 2);
        // A form attribute resolves with a localized type segment and mixed casing.
        let node = gdb
            .node(
                "form_attr/Справочник/номенклатура/ФормаЭлемента/объект",
                ide::GraphDetail::Names,
                None,
            )
            .unwrap()
            .expect("form attribute resolves case-insensitively");
        assert_eq!(node.node.id, "form_attr/Catalog/Номенклатура/ФормаЭлемента/Объект");
        assert_eq!(node.node.kind, "form_attribute");

        // Served edges out of the form carry the `contains` kind (not mislabelled
        // `call`), and reach both UI items and form attributes.
        let neighbors = gdb
            .neighbors(
                &ide::NeighborsParams {
                    id: form,
                    dir: ide::Direction::Out,
                    depth: 1,
                    max_nodes: 50,
                    detail: ide::GraphDetail::Names,
                    provenance_filter: Vec::new(),
                    edge_kind_filter: Vec::new(),
                    call_sites: false,
                    max_call_sites: 0,
                },
                None,
            )
            .unwrap()
            .expect("form node resolves");
        assert!(
            !neighbors.edges.is_empty() && neighbors.edges.iter().all(|e| e.kind == "contains"),
            "all edges out of a form are `contains`: {:?}",
            neighbors.edges.iter().map(|e| e.kind).collect::<Vec<_>>()
        );
    }

    /// A body-only edit to a form module's `.bsl` must leave the form hierarchy and
    /// attribute nodes/edges byte-identical to a full rebuild (build-only structure,
    /// never re-derived by the incremental reprojection).
    #[test]
    fn incremental_body_edit_preserves_form_hierarchy_and_attributes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form_rich(
            root,
            "Номенклатура",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"a\");\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        let module_rel = "Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(
            root,
            module_rel,
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"b\");\nКонецПроцедуры",
        );
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];

        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("incremental update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");

        let (inc_nodes, inc_edges, ..) = dump_data(&db_inc);
        let (full_nodes, full_edges, ..) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes (incl. form_attribute) must match a full rebuild");
        assert_eq!(
            inc_edges, full_edges,
            "edges (incl. form_item hierarchy + form_attribute) must match a full rebuild"
        );
        // The group-hierarchy edge and the form-attribute edges survived the body edit.
        assert!(inc_edges
            .iter()
            .any(|e| e.contains("/ФормаЭлемента/Группа")
                && e.contains("/ФормаЭлемента/ПолеВложенное")));
        assert_eq!(
            inc_edges.iter().filter(|e| e.contains("form_attr/")).count(),
            2,
            "two form_attribute edges preserved: {inc_edges:?}"
        );
    }

    /// Catalog `Товары` with attributes `Артикул` and `Комментарий` and a tabular section
    /// `Цены` whose columns are `columns`.
    fn write_priced_catalog(root: &Path, columns: &[&str]) {
        let attribute = |id: usize, name: &str| {
            format!(
                r#"<Attribute uuid="00000000-0000-0000-0000-0000000010{id:02}"><Properties><Name>{name}</Name><Type><Type>xs:string</Type></Type></Properties></Attribute>"#
            )
        };
        let columns: String =
            columns.iter().enumerate().map(|(i, name)| attribute(i + 10, name)).collect();
        write(
            root,
            "Catalogs/Товары.xml",
            &format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.10">
    <Catalog uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Товары</Name></Properties>
        <ChildObjects>
            {}{}
            <TabularSection uuid="00000000-0000-0000-0000-000000002001">
                <Properties><Name>Цены</Name></Properties>
                <ChildObjects>{columns}</ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Catalog>
</MetaDataObject>"#,
                attribute(1, "Артикул"),
                attribute(2, "Комментарий"),
            ),
        );
    }

    fn query_function(name: &str, query: &str) -> String {
        format!("Функция {name}() Экспорт\nВозврат \"{query}\";\nКонецФункции\n")
    }

    /// A query that reads a tabular-section column links to the column's own node, the one
    /// the metadata catalog declares, and never to an attribute of the object.
    #[test]
    fn query_ref_to_a_tabular_section_column_targets_the_declared_column() {
        const OBJECT: &str = "mdo/Catalog/Товары";
        const PRIORITY: &str = "ts_attr/Catalog/Товары/Цены/Приоритет";
        const ARTICLE: &str = "attribute/Catalog/Товары/Артикул";
        const OBJECT_COMMENT: &str = "attribute/Catalog/Товары/Комментарий";
        const COLUMN_COMMENT: &str = "ts_attr/Catalog/Товары/Цены/Комментарий";
        let cases: &[(&str, &str, &[&str])] = &[
            ("Колонка", "ВЫБРАТЬ Ц.Приоритет ИЗ Справочник.Товары.Цены КАК Ц", &[OBJECT, PRIORITY]),
            ("ДругойРегистр", "ВЫБРАТЬ приоритет ИЗ Справочник.Товары.цены", &[OBJECT, PRIORITY]),
            ("English", "SELECT P.Приоритет FROM Catalog.Товары.Цены AS P", &[OBJECT, PRIORITY]),
            ("Реквизит", "ВЫБРАТЬ Т.Артикул ИЗ Справочник.Товары КАК Т", &[OBJECT, ARTICLE]),
            (
                "ОбщееИмя",
                "ВЫБРАТЬ Т.Комментарий, Ц.Комментарий ИЗ Справочник.Товары КАК Т, \
                 Справочник.Товары.Цены КАК Ц",
                &[OBJECT, OBJECT_COMMENT, COLUMN_COMMENT],
            ),
            (
                "Стандартные",
                "ВЫБРАТЬ Ц.Ссылка, Ц.НомерСтроки ИЗ Справочник.Товары.Цены КАК Ц",
                &[OBJECT],
            ),
            (
                "ЧерезСсылку",
                "ВЫБРАТЬ Ц.Ссылка.Артикул ИЗ Справочник.Товары.Цены КАК Ц",
                &[OBJECT, ARTICLE],
            ),
            (
                "Сортировка",
                "ВЫБРАТЬ Ц.Ссылка.Комментарий КАК Комментарий ИЗ Справочник.Товары.Цены КАК Ц \
                 УПОРЯДОЧИТЬ ПО Комментарий",
                &[OBJECT, OBJECT_COMMENT],
            ),
        ];
        let nested = [
            (
                "ВложеннаяТаблица",
                "ВЫБРАТЬ Т.Цены.(Приоритет, Комментарий) ИЗ Справочник.Товары КАК Т",
            ),
            ("ЧерезТочку", "ВЫБРАТЬ Т.Цены.Комментарий ИЗ Справочник.Товары КАК Т"),
        ];
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_priced_catalog(root, &["Приоритет", "Комментарий"]);
        let module: String = cases
            .iter()
            .map(|(name, query, _)| (name, query))
            .chain(nested.iter().map(|(name, query)| (name, query)))
            .map(|(name, query)| query_function(name, query))
            .collect();
        write_common_module(root, "Запросы", true, &module);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let reads = |method: &str| -> Vec<String> {
            conn.prepare("SELECT to_id FROM edges WHERE kind='query_ref' AND from_id=?1")
                .unwrap()
                .query_map([format!("method/common/Запросы/{method}")], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        for (method, query, expected) in cases {
            let mut expected = expected.to_vec();
            expected.sort_unstable();
            let mut actual = reads(method);
            actual.sort_unstable();
            assert_eq!(actual, expected, "{query}");
        }
        for (method, query) in nested {
            let actual = reads(method);
            assert!(actual.iter().any(|id| id == OBJECT), "{query}: {actual:?}");
            assert!(
                !actual.iter().any(|id| id.starts_with("attribute/")),
                "a column is not an attribute of the object: {query}: {actual:?}"
            );
        }

        let gdb = GraphDb::open(&out).expect("graph database opens");
        let candidates: Vec<String> = gdb
            .resolve("Приоритет", 10)
            .unwrap()
            .candidates
            .into_iter()
            .map(|candidate| candidate.id)
            .collect();
        assert_eq!(candidates, [PRIORITY], "only the declared column bears the name");
    }

    /// Both incremental paths keep a column read equal to a cold build: a body edit that
    /// starts reading a column, and a metadata edit that declares a column a query already
    /// names.
    #[test]
    fn incremental_updates_keep_tabular_section_column_reads_equal_to_a_cold_build() {
        const PRIORITY: &str = "ts_attr/Catalog/Товары/Цены/Приоритет";
        const COMMENT: &str = "ts_attr/Catalog/Товары/Цены/Комментарий";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_priced_catalog(root, &["Приоритет"]);
        let query = |field: &str| {
            query_function("Читать", &format!("ВЫБРАТЬ Ц.{field} ИЗ Справочник.Товары.Цены КАК Ц"))
        };
        write_common_module(root, "Меняется", true, &query("НомерСтроки"));
        write_common_module(root, "Постоянный", true, &query("Комментарий"));

        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        let mut deadline = crate::change_hub::test_support::Patience::new(
            crate::change_hub::test_support::STATE_CEILING,
            Duration::from_millis(10),
        );
        while graph.build_in_flight() {
            assert!(deadline.allows(), "initial graph build did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
        let serving = crate::cache::graph_db_path(root);
        let cold = root.join("cold-columns.db");
        let full_builds = graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst);
        let reads = |column: &str| {
            graph_projection(&serving)
                .1
                .iter()
                .filter(|row| row.contains(column) && row.contains("query_ref"))
                .count()
        };
        assert_eq!((reads(PRIORITY), reads(COMMENT)), (0, 0));

        write_common_module(root, "Меняется", true, &query("Приоритет"));
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&serving), graph_projection(&cold), "after the body edit");
        assert_eq!((reads(PRIORITY), reads(COMMENT)), (1, 0));

        write_priced_catalog(root, &["Приоритет", "Комментарий"]);
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&serving), graph_projection(&cold), "after the metadata edit");
        assert_eq!((reads(PRIORITY), reads(COMMENT)), (1, 1));
        assert_eq!(
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst),
            full_builds,
            "both edits went through the incremental path"
        );
    }

    /// When an extension adopts a base document and spells an attribute, tabular section, or
    /// column in a different case, `contains` and `query_ref` still point to the same nodes,
    /// and incremental body, XML, and module-delete reloads match a cold build.
    #[test]
    fn extension_recased_tabular_section_column_shares_one_graph_node() {
        let base_doc_xml = |attr: &str, section: &str, qty: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.20">
    <Document uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Заказ</Name></Properties>
        <ChildObjects>
            <Attribute uuid="00000000-0000-0000-0000-000000000005">
                <Properties><Name>{attr}</Name><Type><v8:Type>xs:string</v8:Type></Type></Properties>
            </Attribute>
            <TabularSection uuid="00000000-0000-0000-0000-000000000002">
                <Properties><Name>{section}</Name></Properties>
                <ChildObjects>
                    <Attribute uuid="00000000-0000-0000-0000-000000000003">
                        <Properties><Name>{qty}</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
                    </Attribute>
                    <Attribute uuid="00000000-0000-0000-0000-000000000004">
                        <Properties><Name>Цена</Name><Type><v8:Type>xs:decimal</v8:Type></Type></Properties>
                    </Attribute>
                </ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Document>
</MetaDataObject>"#
            )
        };
        let ext_doc_xml = |doc_name: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core" xmlns:xs="http://www.w3.org/2001/XMLSchema" version="2.20">
    <Document uuid="10000000-0000-0000-0000-000000000001">
        <Properties>
            <Name>{doc_name}</Name>
            <ObjectBelonging>Adopted</ObjectBelonging>
            <ExtendedConfigurationObject>00000000-0000-0000-0000-000000000001</ExtendedConfigurationObject>
        </Properties>
        <ChildObjects>
            <Attribute uuid="10000000-0000-0000-0000-000000000005">
                <Properties>
                    <Name>БАЗОВЫЙРЕКВИЗИТ</Name>
                    <ObjectBelonging>Adopted</ObjectBelonging>
                    <Type><v8:Type>xs:string</v8:Type></Type>
                </Properties>
            </Attribute>
            <TabularSection uuid="10000000-0000-0000-0000-000000000002">
                <Properties>
                    <Name>ТОВАРЫ</Name>
                    <ObjectBelonging>Adopted</ObjectBelonging>
                </Properties>
                <ChildObjects>
                    <Attribute uuid="10000000-0000-0000-0000-000000000003">
                        <Properties>
                            <Name>КОЛИЧЕСТВО</Name>
                            <ObjectBelonging>Adopted</ObjectBelonging>
                            <Type><v8:Type>xs:decimal</v8:Type></Type>
                        </Properties>
                    </Attribute>
                </ChildObjects>
            </TabularSection>
        </ChildObjects>
    </Document>
</MetaDataObject>"#
            )
        };
        let initial_base_xml = base_doc_xml("БАЗОВЫЙРЕКВИЗИТ", "ТОВАРЫ", "КОЛИЧЕСТВО");
        let ext_same_doc_xml = ext_doc_xml("Заказ");
        let parsed_base =
            bsl_metadata::xml_parser::parse_document_xml(&initial_base_xml).expect("base parses");
        let parsed_ext = bsl_metadata::xml_parser::parse_document_xml(&ext_same_doc_xml)
            .expect("extension parses");
        assert!(parsed_ext.adopts(&parsed_base), "extension XML must adopt the base document");

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let base = root.join("src/cf");
        let extension = root.join("src/cfe/Расширение");
        fs::create_dir_all(base.join("Documents")).unwrap();
        fs::create_dir_all(extension.join("Documents")).unwrap();
        fs::write(base.join("Configuration.xml"), "<Configuration/>").unwrap();
        fs::write(extension.join("Configuration.xml"), "<Configuration/>").unwrap();
        fs::write(base.join("Documents/Заказ.xml"), &initial_base_xml).unwrap();
        fs::write(extension.join("Documents/Заказ.xml"), &ext_same_doc_xml).unwrap();
        write_common_module(&base, "Прочее", true, "Процедура П()\nКонецПроцедуры\n");
        write_common_module(
            &extension,
            "Чтение",
            true,
            &query_function(
                "Получить",
                "ВЫБРАТЬ Т.Количество, Т.Цена, Т.Ссылка.БазовыйРеквизит \
                 ИЗ Документ.Заказ.Товары КАК Т",
            ),
        );
        fs::write(
            root.join("bsl-analyzer.toml"),
            "[source]\nroot = \"src/cf\"\nextensions = [\n  { name = \"Расширение\", path = \"src/cfe/Расширение\", scope = \"InfoBase\" },\n]\n",
        )
        .unwrap();

        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        let mut deadline = crate::change_hub::test_support::Patience::new(
            crate::change_hub::test_support::STATE_CEILING,
            Duration::from_millis(10),
        );
        while graph.build_in_flight() {
            assert!(deadline.allows(), "initial graph build did not settle");
            std::thread::sleep(Duration::from_millis(10));
        }
        let serving = crate::cache::graph_db_path(root);
        let cold = root.join("cold-extension.db");

        // 1. Base XML changes casing while the extension keeps its upper-case adopted spelling.
        fs::write(
            base.join("Documents/Заказ.xml"),
            base_doc_xml("БазовыйРеквизит", "Товары", "Количество"),
        )
        .unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&serving), graph_projection(&cold), "after base XML recase");
        let pairs = |db_path: &Path, kind: &str, prefix: &str| -> Vec<String> {
            let conn = Connection::open(db_path).unwrap();
            let mut out: Vec<String> = conn
                .prepare("SELECT to_id FROM edges WHERE kind = ?1 AND to_id LIKE ?2")
                .unwrap()
                .query_map(rusqlite::params![kind, prefix], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            out.sort();
            out
        };
        assert_eq!(
            pairs(&serving, "contains", "ts_attr/%"),
            ["ts_attr/Document/Заказ/Товары/Количество", "ts_attr/Document/Заказ/Товары/Цена"]
        );
        assert_eq!(
            pairs(&serving, "query_ref", "ts_attr/%"),
            pairs(&serving, "contains", "ts_attr/%")
        );
        assert_eq!(
            pairs(&serving, "contains", "attribute/%"),
            ["attribute/Document/Заказ/БазовыйРеквизит"]
        );
        assert_eq!(
            pairs(&serving, "query_ref", "attribute/%"),
            pairs(&serving, "contains", "attribute/%")
        );

        // 2. Body edit in the extension module publishes incrementally (never Refused).
        write_common_module(
            &extension,
            "Чтение",
            true,
            &query_function("Получить", "ВЫБРАТЬ Т.Цена ИЗ Документ.Заказ.Товары КАК Т"),
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        build_cold_graph(root, &cold);
        assert_eq!(
            graph_projection(&serving),
            graph_projection(&cold),
            "after extension body edit"
        );

        // 3. Removing the extension module keeps the catalog equal to a cold build.
        fs::remove_file(extension.join("CommonModules/Чтение/Ext/Module.bsl")).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 4, 0),
            PublishAttemptOutcome::Published
        ));
        build_cold_graph(root, &cold);
        assert_eq!(graph_projection(&serving), graph_projection(&cold), "after module removal");

        // 4. Even when the extension also spells the adopted document name in upper case
        //    (`ЗАКАЗ`, lexicographically earlier than `Заказ`), cold build keeps base member
        //    spellings shared between `contains` and `query_ref`.
        fs::remove_file(extension.join("Documents/Заказ.xml")).unwrap();
        fs::write(extension.join("Documents/ЗАКАЗ.xml"), ext_doc_xml("ЗАКАЗ")).unwrap();
        write_common_module(
            &extension,
            "Чтение",
            true,
            &query_function(
                "Получить",
                "ВЫБРАТЬ Т.Количество, Т.Цена, Т.Ссылка.БазовыйРеквизит \
                 ИЗ Документ.Заказ.Товары КАК Т",
            ),
        );
        let cold_upper = root.join("cold-upper-doc.db");
        build_cold_graph(root, &cold_upper);
        assert_eq!(
            pairs(&cold_upper, "query_ref", "ts_attr/%"),
            pairs(&cold_upper, "contains", "ts_attr/%")
        );
        assert_eq!(
            pairs(&cold_upper, "query_ref", "attribute/%"),
            pairs(&cold_upper, "contains", "attribute/%")
        );
    }

    /// The metadata-catalog pass materialises every object's declared structure as
    /// `contains` edges, INDEPENDENT of whether code references the object. A catalog
    /// touched by no code still gets its attribute / tabular-section / column nodes.
    #[test]
    fn sqlite_build_includes_mdo_attribute_catalog() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        // Контрагенты has attributes + a tabular section but is referenced by NO code.
        write_catalog_with_attributes(root, "Контрагенты", 1);
        // A module exists only so the build has a batch to iterate (and to prove the
        // catalog object needs no code reference to appear).
        write_common_module(root, "Альфа", true, "Процедура П() Экспорт КонецПроцедуры");

        let (_, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let count = |sql: &str| -> usize {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize
        };
        let edge = |from: &str, to: &str| -> usize {
            count(&format!(
                "SELECT COUNT(*) FROM edges WHERE kind='contains' \
                 AND from_id='{from}' AND to_id='{to}'"
            ))
        };
        let mdo = "mdo/Catalog/Контрагенты";
        // The object node exists though no code references it.
        assert_eq!(count(&format!("SELECT COUNT(*) FROM nodes WHERE id='{mdo}'")), 1);
        // mdo -> top-level attribute.
        assert_eq!(
            edge(mdo, "attribute/Catalog/Контрагенты/ИНН"),
            1,
            "mdo -> attribute (top-level)"
        );
        // mdo -> tabular_section -> column.
        assert_eq!(
            edge(mdo, "tabular_section/Catalog/Контрагенты/Товары"),
            1,
            "mdo -> tabular_section"
        );
        assert_eq!(
            edge(
                "tabular_section/Catalog/Контрагенты/Товары",
                "ts_attr/Catalog/Контрагенты/Товары/Цена"
            ),
            1,
            "tabular_section -> column"
        );
        assert_eq!(count("SELECT COUNT(*) FROM nodes WHERE kind='tabular_section'"), 1);

        let gdb = GraphDb::open(&out).expect("graph database opens");
        let overview = gdb.overview(10, None).unwrap();
        assert_eq!(overview.tabular_sections, 1);
        // ИНН + Цена both stored as `attribute`-kind nodes.
        assert_eq!(overview.attributes, 2);

        // The tabular-section column resolves with a localized type + mixed casing.
        let node = gdb
            .node("ts_attr/Справочник/контрагенты/товары/цена", ide::GraphDetail::Names, None)
            .unwrap()
            .expect("ts column resolves case-insensitively");
        assert_eq!(node.node.id, "ts_attr/Catalog/Контрагенты/Товары/Цена");
        assert_eq!(node.node.kind, "attribute");
        // And the tabular-section node itself.
        let ts = gdb
            .node("tabular_section/Справочник/Контрагенты/Товары", ide::GraphDetail::Names, None)
            .unwrap()
            .expect("tabular section resolves");
        assert_eq!(ts.node.kind, "tabular_section");
    }

    /// A body-only edit leaves the whole metadata catalog (attributes, tabular
    /// sections, columns) byte-identical to a full rebuild — it is build-only, never
    /// re-derived incrementally, and the catalog is stable under body edits.
    #[test]
    fn incremental_body_edit_preserves_mdo_attribute_catalog() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog_with_attributes(root, "Контрагенты", 1);
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура П() Экспорт\nСообщить(\"a\");\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        let module_rel = "CommonModules/Альфа/Ext/Module.bsl";
        write(
            root,
            module_rel,
            "&НаСервере\nПроцедура П() Экспорт\nСообщить(\"b\");\nКонецПроцедуры",
        );
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];

        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("incremental update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");

        let (inc_nodes, inc_edges, inc_indeg, ..) = dump_data(&db_inc);
        let (full_nodes, full_edges, full_indeg, ..) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "catalog nodes must match a full rebuild");
        assert_eq!(inc_edges, full_edges, "catalog contains edges must match a full rebuild");
        assert_eq!(inc_indeg, full_indeg, "in-degree must match a full rebuild");
        // The catalog structure is present and survived the body edit.
        assert!(inc_nodes.iter().any(|n| n.contains("tabular_section/Catalog/Контрагенты/Товары")));
        assert!(inc_edges.iter().any(|e| e.contains("ts_attr/Catalog/Контрагенты/Товары/Цена")));
    }

    /// The form's data model links to the object structure it mirrors: a UI field's
    /// data path → the object attribute / tabular-section column it shows, and a
    /// Ref-typed form attribute → its backing object. A standard attribute and a broken
    /// path produce no edge (no dangling).
    #[test]
    fn sqlite_build_links_form_data_to_object_fields() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog_with_attributes(root, "Контрагенты", 1);
        write_catalog_form_databinding(
            root,
            "Контрагенты",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nКонецПроцедуры",
        );

        let (_, files) = load_workspace_db(root).expect("workspace loads");
        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");

        let conn = Connection::open(&out).unwrap();
        let count = |sql: &str| -> usize {
            conn.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap() as usize
        };
        let bind = |from: &str, to: &str| -> usize {
            count(&format!(
                "SELECT COUNT(*) FROM edges WHERE kind='data_binding' \
                 AND from_id='{from}' AND to_id='{to}'"
            ))
        };
        let item = |name: &str| format!("form_item/Catalog/Контрагенты/ФормаЭлемента/{name}");

        // UI field → object attribute, and → tabular-section column.
        assert_eq!(
            bind(&item("ПолеИНН"), "attribute/Catalog/Контрагенты/ИНН"),
            1,
            "field ПолеИНН shows Контрагенты.ИНН"
        );
        assert_eq!(
            bind(&item("ПолеЦена"), "ts_attr/Catalog/Контрагенты/Товары/Цена"),
            1,
            "field ПолеЦена shows the Товары.Цена column"
        );
        // Ref-typed form attribute → its backing object.
        assert_eq!(
            bind("form_attr/Catalog/Контрагенты/ФормаЭлемента/Объект", "mdo/Catalog/Контрагенты"),
            1,
            "form attribute Объект is backed by Контрагенты"
        );

        // A platform standard attribute is not in the catalog → no edge; a `~` path is
        // skipped. Neither dangles.
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM edges WHERE kind='data_binding' \
                   AND to_id LIKE '%/Контрагенты/Код'"
            ),
            0,
            "standard attribute Код is not linked"
        );
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM edges e WHERE e.kind='data_binding' \
             AND e.from_id='{}'",
                item("ПолеБитый")
            )),
            0,
            "broken ~ path produces no binding"
        );
        // A path through a non-Ref form attribute (`Прочее.Что`) and one deeper than a
        // tabular-section column (`Объект.Товары.Цена.Лишнее`) both resolve to nothing.
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM edges WHERE kind='data_binding' \
                 AND from_id='{}'",
                item("ПолеПрочее")
            )),
            0,
            "data path through a non-Ref attribute is not linked"
        );
        assert_eq!(
            count(&format!(
                "SELECT COUNT(*) FROM edges WHERE kind='data_binding' \
                 AND from_id='{}'",
                item("ПолеГлубокий")
            )),
            0,
            "data path deeper than a tabular-section column is not linked"
        );
        // Exactly three data_binding edges total (ИНН, Цена, Объект).
        assert_eq!(count("SELECT COUNT(*) FROM edges WHERE kind='data_binding'"), 3);
        // Every data_binding endpoint resolves to a real node (no dangling).
        assert_eq!(
            count(
                "SELECT COUNT(*) FROM edges e WHERE e.kind='data_binding' \
                 AND (e.from_id NOT IN (SELECT id FROM nodes) \
                   OR e.to_id NOT IN (SELECT id FROM nodes))"
            ),
            0,
            "no dangling data_binding endpoints"
        );

        // Served via SQLite: the edge carries the `data_binding` kind, and an inbound
        // query answers "which forms show this object field".
        let gdb = GraphDb::open(&out).expect("graph database opens");
        let neighbors = gdb
            .neighbors(
                &ide::NeighborsParams {
                    id: "attribute/Catalog/Контрагенты/ИНН",
                    dir: ide::Direction::In,
                    depth: 1,
                    max_nodes: 50,
                    detail: ide::GraphDetail::Names,
                    provenance_filter: Vec::new(),
                    edge_kind_filter: Vec::new(),
                    call_sites: false,
                    max_call_sites: 0,
                },
                None,
            )
            .unwrap()
            .expect("attribute node resolves");
        assert!(
            neighbors.edges.iter().any(|e| e.kind == "data_binding"),
            "the field's inbound edges include a data_binding from the form item: {:?}",
            neighbors.edges.iter().map(|e| e.kind).collect::<Vec<_>>()
        );
    }

    /// A body-only edit to a form module's `.bsl` leaves the `data_binding` cross-links
    /// byte-identical to a full rebuild — build-only, never re-derived incrementally.
    #[test]
    fn incremental_body_edit_preserves_data_binding_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog_with_attributes(root, "Контрагенты", 1);
        write_catalog_form_databinding(
            root,
            "Контрагенты",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"a\");\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        let module_rel = "Catalogs/Контрагенты/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(
            root,
            module_rel,
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"b\");\nКонецПроцедуры",
        );
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];

        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("incremental update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");

        let (inc_nodes, inc_edges, ..) = dump_data(&db_inc);
        let (full_nodes, full_edges, ..) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes must match a full rebuild");
        assert_eq!(inc_edges, full_edges, "data_binding edges must match a full rebuild");
        assert_eq!(
            inc_edges.iter().filter(|e| e.contains("data_binding")).count(),
            3,
            "three data_binding edges preserved: {inc_edges:?}"
        );
    }

    #[test]
    fn incremental_update_accepts_declared_aux_casing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Бета references the SAME catalog with a different spelling.
        write(
            root,
            "CommonModules/Бета/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагБ() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.НОМЕНКЛАТУРА\";\nКонецПроцедуры",
        );
        let changed = vec![root.join("CommonModules/Бета/Ext/Module.bsl").canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        let result = update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta());
        result.expect("declared spelling is independent of reference order");
        let cold = root.join(".build/cold.db");
        build_whole_graph(root, &cold, 1, &meta()).unwrap();
        assert_eq!(graph_projection(&db_inc), graph_projection(&cold));
    }

    #[test]
    fn incremental_update_drops_shared_declared_reference() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        let body = "&НаСервере\nПроцедура {m}() Экспорт\n\
                    Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры";
        write_common_module(root, "Альфа", true, &body.replace("{m}", "ШагА"));
        write_common_module(root, "Бета", true, &body.replace("{m}", "ШагБ"));

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Бета drops its query; Альфа still references Номенклатура (it survives).
        write(
            root,
            "CommonModules/Бета/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагБ() Экспорт\nКонецПроцедуры",
        );
        let changed = vec![root.join("CommonModules/Бета/Ext/Module.bsl").canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        let result = update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta());
        result.expect("declared spelling is independent of reference order");
        let cold = root.join(".build/cold.db");
        build_whole_graph(root, &cold, 1, &meta()).unwrap();
        assert_eq!(graph_projection(&db_inc), graph_projection(&cold));
    }

    #[test]
    fn incremental_update_keeps_declared_id_across_first_reference_edits() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        write_catalog(root, "Номенклатура", 1);
        let body = |name: &str| {
            let query = if name.is_empty() {
                String::new()
            } else {
                format!("Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.{name}\";")
            };
            format!("&НаСервере\nПроцедура Шаг() Экспорт\n{query}\nКонецПроцедуры")
        };
        for module in ["Альфа", "Бета"] {
            write_common_module(root, module, true, &body("НОМЕНКЛАТУРА"));
        }
        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let out = root.join(".build");
        fs::create_dir_all(&out).unwrap();
        let mut previous = out.join("initial.db");
        build_whole_graph(root, &previous, 1, &meta).unwrap();
        for (step, (module, spelling)) in [
            ("Альфа", "Номенклатура"),
            ("Альфа", "НОМЕНКЛАТУРА"),
            ("Альфа", ""),
            ("Бета", ""),
            ("Бета", "номенклатура"),
        ]
        .into_iter()
        .enumerate()
        {
            let id = "mdo/Catalog/Номенклатура";
            let count: i64 = Connection::open(&previous)
                .unwrap()
                .query_row("SELECT count(*) FROM nodes WHERE id=?1", [id], |r| r.get(0))
                .unwrap();
            assert_eq!(count, i64::from(step != 4), "before edit {step}");
            let path = format!("CommonModules/{module}/Ext/Module.bsl");
            write(root, &path, &body(spelling));
            let changed = [root.join(path).canonicalize().unwrap()];
            let next = out.join(format!("patch{step}.db"));
            let cold = out.join(format!("cold{step}.db"));
            update_bodies_for_test(root, &previous, &next, &changed, 1, &meta).unwrap();
            build_whole_graph(root, &cold, 2, &meta).unwrap();
            assert_eq!(graph_projection(&next), graph_projection(&cold), "edit {step}");
            previous = next;
        }
    }

    #[test]
    fn incremental_update_rebuilds_when_the_declaration_changes_under_the_same_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        write_catalog_with_attributes(root, "Товары", 1);
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура Шаг() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Т.ИНН ИЗ Справочник.товары КАК Т\";\nКонецПроцедуры",
        );
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        let path = root.join("Catalogs/Товары.xml");
        let xml = fs::read_to_string(&path).unwrap();
        fs::write(&path, xml.replacen("<Name>Товары", "<Name>ТОВАРЫ", 1)).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::FallBack
        ));
        let cold = root.join("cold.db");
        build_cold_graph(root, &cold);
        let db = Connection::open(cold).unwrap();
        for id in [
            "mdo/Catalog/ТОВАРЫ",
            "attribute/Catalog/ТОВАРЫ/ИНН",
            "tabular_section/Catalog/ТОВАРЫ/Товары",
            "ts_attr/Catalog/ТОВАРЫ/Товары/Цена",
        ] {
            let present: bool = db
                .query_row("SELECT EXISTS(SELECT 1 FROM nodes WHERE id=?1)", [id], |r| r.get(0))
                .unwrap();
            assert!(present, "{id}");
        }
    }

    #[test]
    fn incremental_update_publishes_with_mixed_declared_casing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Номенклатура", 1);
        // Альфа (earlier file-id) and Гамма spell the same catalog differently.
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Гамма",
            true,
            "&НаСервере\nПроцедура ШагГ() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.НОМЕНКЛАТУРА\";\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        let variants: String = Connection::open(&db_pre)
            .unwrap()
            .query_row("SELECT value FROM meta WHERE key='casing_variants'", [], |r| r.get(0))
            .unwrap();
        assert!(
            !variants.lines().any(|k| k == "catalog/номенклатура"),
            "declared names must not block patches: {variants:?}"
        );

        let mut graph = GraphState::for_workspace(root.to_path_buf());
        graph.drift_interval = Duration::ZERO;
        graph.ensure_loading();
        wait_ready(&graph);
        let before = graph.snapshot().unwrap();

        lock_recover(&graph.incremental_decisions).clear();
        write(
            root,
            "CommonModules/Альфа/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагА() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Наименование ИЗ Справочник.Номенклатура\";\nКонецПроцедуры",
        );
        let changed = vec![root.join("CommonModules/Альфа/Ext/Module.bsl").canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        let result = update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta());
        result.expect("a known spelling permits body updates");
        assert!(graph.freshness(&before).stale);
        drop(before);
        wait_until_within(
            &graph,
            test_utils::wait::hang_guard(Duration::from_secs(5)),
            "an edit touching a mixed-case object to publish incrementally",
            || {
                graph.snapshot().is_some_and(|snap| snap.generation == 2)
                    && !lock_recover(&graph.incremental_decisions).is_empty()
            },
        );
        assert_eq!(&*lock_recover(&graph.incremental_decisions), &["published"]);
        assert!(!graph.freshness(&graph.snapshot().unwrap()).stale);
        let cold = root.join("cold.db");
        build_whole_graph(root, &cold, 2, &meta()).unwrap();
        assert_eq!(graph_projection(&crate::cache::graph_db_path(root)), graph_projection(&cold));
    }

    #[test]
    fn incremental_body_edit_preserves_recased_declared_form_owner_without_duplicates() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        write_catalog(root, "Номенклатура", 1);
        write_catalog_form(
            root,
            "НОМЕНКЛАТУРА",
            "ФормаЭлемента",
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"a\");\nКонецПроцедуры",
        );
        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).unwrap();

        let module_rel = "Catalogs/НОМЕНКЛАТУРА/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(
            root,
            module_rel,
            "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"b\");\nКонецПроцедуры",
        );
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta()).unwrap();

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).unwrap();
        assert_eq!(graph_projection(&db_inc), graph_projection(&db_full));
        let contains_edges: i64 = Connection::open(&db_inc)
            .unwrap()
            .query_row("SELECT count(*) FROM edges WHERE kind='contains'", [], |r| r.get(0))
            .unwrap();
        assert_eq!(contains_edges, 3);
    }

    #[test]
    fn incremental_body_edit_preserves_extension_sibling_form_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write_catalog(root, "Номенклатура", 1);
        write_common_module(
            root,
            "Поиск",
            true,
            "&НаСервере\nПроцедура П() Экспорт\nЗапрос = \"ВЫБРАТЬ Код ИЗ Справочник.НОМЕНКЛАТУРА\";\nКонецПроцедуры",
        );
        let handler = |tag: &str| {
            format!(
                "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"{tag}\");\nКонецПроцедуры"
            )
        };
        write_catalog_form(root, "Номенклатура", "ФормаЭлемента", &handler("a"));
        write_catalog_form(&root.join("ext/a"), "Номенклатура", "ФормаЭлемента", &handler("ext"));

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).unwrap();

        let module_rel = "Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(root, module_rel, &handler("b"));
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta()).unwrap();

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).unwrap();
        assert_eq!(graph_projection(&db_inc), graph_projection(&db_full));
        let form_edges: i64 = Connection::open(&db_inc)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM edges WHERE from_id='mdo/Catalog/Номенклатура' AND to_id='form/Catalog/Номенклатура/ФормаЭлемента'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(form_edges, 2);
    }

    #[test]
    fn adopted_extension_with_foreign_uuid_does_not_pin_base_spelling() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write(
            root,
            "Documents/Заказ.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Document uuid="00000000-0000-0000-0000-000000000001">
        <Properties><Name>Заказ</Name></Properties>
        <ChildObjects/>
    </Document>
</MetaDataObject>"#,
        );
        write(
            root,
            "ext/a/Documents/ЗАКАЗ.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Document uuid="00000000-0000-0000-0000-000000000002">
        <Properties>
            <Name>ЗАКАЗ</Name>
            <ObjectBelonging>Adopted</ObjectBelonging>
            <ExtendedConfigurationObject>00000000-0000-0000-0000-000000000099</ExtendedConfigurationObject>
        </Properties>
        <ChildObjects/>
    </Document>
</MetaDataObject>"#,
        );
        write_common_module(
            root,
            "Чтение",
            true,
            "&НаСервере\nПроцедура П() Экспорт\nЗапрос = \"ВЫБРАТЬ * ИЗ Документ.ЗАКАЗ\";\nКонецПроцедуры",
        );
        let cold = root.join("cold.db");
        build_cold_graph(root, &cold);
        let db = Connection::open(&cold).unwrap();
        let target: String = db
            .query_row(
                "SELECT to_id FROM edges WHERE kind='query_ref' AND to_id LIKE 'mdo/%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(target, "mdo/Document/ЗАКАЗ");
        let variants: String = db
            .query_row("SELECT value FROM meta WHERE key='casing_variants'", [], |r| r.get(0))
            .unwrap();
        assert!(
            variants.lines().any(|k| k == "document/заказ"),
            "foreign-UUID adopted overlay must remain unpinned and guarded: {variants:?}"
        );
    }

    #[test]
    fn incremental_update_rebuilds_when_role_declaration_changes_under_same_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        write_catalog(root, "Товары", 1);
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура Шаг() Экспорт\nКонецПроцедуры",
        );
        write(
            root,
            "Roles/Роль1.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Role uuid="00000000-0000-0000-0000-000000000010">
        <Properties><Name>Роль1</Name></Properties>
    </Role>
</MetaDataObject>"#,
        );
        write(
            root,
            "Roles/Роль1/Ext/Rights.xml",
            r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles">
    <object><name>Catalog.Товары</name><right><name>Read</name><value>true</value></right></object>
</Rights>"#,
        );
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        let path = root.join("Roles/Роль1.xml");
        let xml = fs::read_to_string(&path).unwrap();
        fs::write(&path, xml.replacen("<Name>Роль1", "<Name>РОЛЬ1", 1)).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::FallBack
        ));
    }

    #[test]
    fn incremental_update_falls_back_and_publishes_for_undeclared_mixed_casing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nСправочники.Необъявленный.НайтиПоКоду(\"1\");\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт\nСправочники.НЕОБЪЯВЛЕННЫЙ.НайтиПоКоду(\"1\");\nКонецПроцедуры",
        );
        let mut graph = GraphState::for_workspace(root.to_path_buf());
        graph.drift_interval = Duration::ZERO;
        graph.ensure_loading();
        wait_ready(&graph);
        let before = graph.snapshot().unwrap();
        lock_recover(&graph.incremental_decisions).clear();

        write(
            root,
            "CommonModules/Альфа/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагА() Экспорт\nСправочники.Необъявленный.НайтиПоКоду(\"2\");\nКонецПроцедуры",
        );
        assert!(graph.freshness(&before).stale);
        drop(before);
        wait_until_within(
            &graph,
            test_utils::wait::hang_guard(Duration::from_secs(5)),
            "undeclared mixed-casing edit to fall back and publish revision 2",
            || {
                graph.snapshot().is_some_and(|snap| snap.generation == 2)
                    && !lock_recover(&graph.incremental_decisions).is_empty()
            },
        );
        assert_eq!(&*lock_recover(&graph.incremental_decisions), &["unsafe_aux_casing"]);
        assert!(!graph.freshness(&graph.snapshot().unwrap()).stale);
    }

    #[cfg(unix)]
    #[test]
    fn incremental_body_edit_does_not_duplicate_symlinked_extension_form_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write_catalog(root, "Номенклатура", 1);
        let handler = |tag: &str| {
            format!(
                "&НаКлиенте\nПроцедура ПриОткрытии(Отказ)\nСообщить(\"{tag}\");\nКонецПроцедуры"
            )
        };
        write_catalog_form(root, "Номенклатура", "ФормаЭлемента", &handler("a"));
        write_catalog_form(&root.join("ext/a"), "Номенклатура", "ФормаЭлемента", &handler("ext"));
        std::os::unix::fs::symlink(
            "ФормаЭлемента",
            root.join("ext/a/Catalogs/Номенклатура/Forms/Alias"),
        )
        .unwrap();

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).unwrap();

        let module_rel = "Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(root, module_rel, &handler("b"));
        let changed = vec![root.join(module_rel).canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta()).unwrap();

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).unwrap();
        assert_eq!(graph_projection(&db_inc), graph_projection(&db_full));
        let alias_edges: i64 = Connection::open(&db_inc)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM edges WHERE from_id='mdo/Catalog/Номенклатура' AND to_id='form/Catalog/Номенклатура/Alias'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(alias_edges, 1);

        // Creating a new symlink to an edited form changes its walked form key between
        // builds, so the incremental path must fall back rather than leave the old form.
        let dir2 = stdx::test_temp::tempdir().unwrap();
        let root2 = dir2.path();
        write_extension_workspace(root2, false);
        write_catalog(root2, "Номенклатура", 1);
        write_catalog_form(&root2.join("ext/a"), "Номенклатура", "ФормаЭлемента", &handler("a"));
        let graph = GraphState::for_workspace(root2.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);
        std::os::unix::fs::symlink(
            "ФормаЭлемента",
            root2.join("ext/a/Catalogs/Номенклатура/Forms/Alias"),
        )
        .unwrap();
        write(
            root2,
            "ext/a/Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl",
            &handler("b"),
        );
        assert!(matches!(
            graph.try_incremental_reload(root2, 2, 0),
            PublishAttemptOutcome::FallBack
        ));

        // Removing a previously-winning symlink also changes the walked form key back to
        // the physical name; the patch must reject stale form prefixes rather than leak Alias.
        std::fs::remove_file(root.join("ext/a/Catalogs/Номенклатура/Forms/Alias")).unwrap();
        let ext_rel = "ext/a/Catalogs/Номенклатура/Forms/ФормаЭлемента/Ext/Form/Module.bsl";
        write(root, ext_rel, &handler("c"));
        let ext_changed = vec![root.join(ext_rel).canonicalize().unwrap()];
        let db_after_rm = root.join(".build/after_rm.db");
        assert!(
            update_bodies_for_test(root, &db_pre, &db_after_rm, &ext_changed, 1, &meta()).is_err(),
            "removing a winning form symlink must fall back instead of leaking old form edges"
        );

        // The same fallback must hold when the form module has no methods or module edges.
        let dir3 = stdx::test_temp::tempdir().unwrap();
        let root3 = dir3.path();
        write_extension_workspace(root3, false);
        write_catalog(root3, "Номенклатура", 1);
        write_catalog_form(&root3.join("ext/a"), "Номенклатура", "ФормаЭлемента", "// ext");
        std::os::unix::fs::symlink(
            "ФормаЭлемента",
            root3.join("ext/a/Catalogs/Номенклатура/Forms/Alias"),
        )
        .unwrap();
        let db3_pre = root3.join(".build/pre.db");
        fs::create_dir_all(db3_pre.parent().unwrap()).unwrap();
        build_whole_graph(root3, &db3_pre, 1, &meta()).unwrap();
        std::fs::remove_file(root3.join("ext/a/Catalogs/Номенклатура/Forms/Alias")).unwrap();
        write(root3, ext_rel, "// changed");
        let ext3_changed = vec![root3.join(ext_rel).canonicalize().unwrap()];
        let db3_after_rm = root3.join(".build/after_rm.db");
        assert!(
            update_bodies_for_test(root3, &db3_pre, &db3_after_rm, &ext3_changed, 1, &meta())
                .is_err(),
            "removing a winning form symlink for a comment-only module must fall back"
        );

        // Removing both the symlink and the comment-only form module itself must also fall back.
        std::fs::remove_file(&ext3_changed[0]).unwrap();
        let db3_after_del = root3.join(".build/after_del.db");
        assert!(
            update_bodies_for_test(root3, &db3_pre, &db3_after_del, &ext3_changed, 1, &meta())
                .is_err(),
            "deleting a symlinked comment-only form module must fall back"
        );
    }

    #[test]
    fn incremental_update_rebuilds_when_base_role_renames_despite_extension_namesake() {
        for role_dir in ["Roles", "Роли"] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            write_extension_workspace(root, false);
            write_catalog(root, "Товары", 1);
            let role_xml = format!("{role_dir}/Роль1.xml");
            write(
                root,
                &role_xml,
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Role uuid="00000000-0000-0000-0000-000000000010">
        <Properties><Name>Роль1</Name></Properties>
    </Role>
</MetaDataObject>"#,
            );
            write(
                root,
                &format!("{role_dir}/Роль1/Ext/Rights.xml"),
                r#"<?xml version="1.0" encoding="UTF-8"?>
<Rights xmlns="http://v8.1c.ru/8.2/roles">
    <object><name>Catalog.Товары</name><right><name>Read</name><value>true</value></right></object>
</Rights>"#,
            );
            write(
                root,
                "ext/a/Roles/Роль1.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" version="2.20">
    <Role uuid="00000000-0000-0000-0000-000000000011">
        <Properties><Name>Роль1</Name></Properties>
    </Role>
</MetaDataObject>"#,
            );
            let graph = GraphState::for_workspace(root.to_path_buf());
            graph.ensure_loading();
            wait_ready(&graph);

            let path = root.join(&role_xml);
            let xml = fs::read_to_string(&path).unwrap();
            fs::write(&path, xml.replacen("<Name>Роль1", "<Name>Роль2", 1)).unwrap();
            assert!(
                matches!(graph.try_incremental_reload(root, 2, 0), PublishAttemptOutcome::FallBack),
                "role rename in {role_dir} must fall back"
            );
        }
    }

    #[test]
    fn adding_form_module_for_unpinned_recased_owner_falls_back_to_match_cold_build() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write(
            root,
            "Catalogs/Товары.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Catalog uuid="00000000-0000-0000-0000-000000000001"><Properties><Name>Товары</Name><CodeLength>9</CodeLength></Properties><ChildObjects/></Catalog></MetaDataObject>"#,
        );
        write(
            root,
            "ext/a/Catalogs/Товары.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Catalog uuid="00000000-0000-0000-0000-000000000002"><Properties><Name>Товары</Name><CodeLength>9</CodeLength><ObjectBelonging>Adopted</ObjectBelonging><ExtendedConfigurationObject>00000000-0000-0000-0000-000000000099</ExtendedConfigurationObject></Properties><ChildObjects/></Catalog></MetaDataObject>"#,
        );
        write(
            root,
            "Catalogs/ТОВАРЫ/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform"><ChildItems><InputField name="Поле1" id="1"/></ChildItems></Form>"#,
        );
        let graph = GraphState::for_workspace(root.to_path_buf());
        graph.ensure_loading();
        wait_ready(&graph);

        write(
            root,
            "Catalogs/ТОВАРЫ/Forms/Карточка/Ext/Form/Module.bsl",
            "&НаСервере\nПроцедура П()\nЗапрос = \"ВЫБРАТЬ * ИЗ Справочник.ТОВАРЫ\";\nКонецПроцедуры",
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::FallBack
        ));
    }

    #[test]
    fn incremental_update_introduces_mixed_declared_casing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_catalog(root, "Товары", 1);
        // Neither module references Товары yet.
        write_common_module(
            root,
            "Альфа",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Бета",
            true,
            "&НаСервере\nПроцедура ШагБ() Экспорт\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Both modules now reference Товары with inconsistent casing.
        write(
            root,
            "CommonModules/Альфа/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагА() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.Товары\";\nКонецПроцедуры",
        );
        write(
            root,
            "CommonModules/Бета/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагБ() Экспорт\n\
             Запрос = \"ВЫБРАТЬ Код ИЗ Справочник.ТОВАРЫ\";\nКонецПроцедуры",
        );
        let changed = vec![
            root.join("CommonModules/Альфа/Ext/Module.bsl").canonicalize().unwrap(),
            root.join("CommonModules/Бета/Ext/Module.bsl").canonicalize().unwrap(),
        ];
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("multi-file body-only update succeeds (current result is still correct)");

        let variants: String = Connection::open(&db_inc)
            .unwrap()
            .query_row("SELECT value FROM meta WHERE key='casing_variants'", [], |r| r.get(0))
            .unwrap();
        assert!(
            !variants.lines().any(|k| k == "catalog/товары"),
            "a known declaration remains stable: {variants:?}"
        );

        // And the incremental DB is still byte-identical to a full rebuild of this tree.
        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");
        let (inc_nodes, inc_edges, _, inc_unres) = dump_data(&db_inc);
        let (full_nodes, full_edges, _, full_unres) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes match a full rebuild");
        assert_eq!(inc_edges, full_edges, "edges match a full rebuild");
        assert_eq!(inc_unres, full_unres, "unresolved_calls match a full rebuild");

        // The persisted variant set is byte-identical too (both sides sort).
        let variants_meta = |path: &Path| -> String {
            Connection::open(path)
                .unwrap()
                .query_row("SELECT value FROM meta WHERE key='casing_variants'", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(
            variants_meta(&db_inc),
            variants_meta(&db_full),
            "casing_variants meta row matches a full rebuild byte-for-byte"
        );
    }

    /// Caller-delta path: removing an exported method from B must update B's resolved
    /// callers (their edge to the removed method vanishes) byte-identically to a full
    /// rebuild. The reprojection set is the one `caller_delta_plan` derives.
    #[test]
    fn caller_delta_update_matches_full_rebuild_on_method_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(
            root,
            "Ядро",
            true,
            "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры\nПроцедура Н() Экспорт КонецПроцедуры",
        );
        write_common_module(
            root,
            "Алиса",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nЯдро.М();\nКонецПроцедуры",
        );
        write_common_module(
            root,
            "Вера",
            true,
            "&НаСервере\nПроцедура ШагВ() Экспорт\nЯдро.Н();\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Remove Ядро.М (keep Н) — a signature change that only shrinks the resolvable
        // surface, so it is caller-delta-safe.
        write(
            root,
            "CommonModules/Ядро/Ext/Module.bsl",
            "&НаСервере\nПроцедура Н() Экспорт КонецПроцедуры",
        );
        let core_path = root.join("CommonModules/Ядро/Ext/Module.bsl").canonicalize().unwrap();
        let core_key = core_path.to_string_lossy().into_owned();

        let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&core_path)).unwrap();
        let profile = profiles.get(&core_key).expect("profiled Ядро");
        let project = crate::graph::ProjectSnapshot::load(root);
        let callers = crate::graph_db::caller_delta_plan(
            &db_pre,
            &[(core_key.as_str(), profile)],
            project.search_roots.as_ref(),
        )
        .unwrap()
        .expect("method removal is caller-delta-safe");
        // Both Алиса (called the removed М) and Вера (called Н) are resolved callers.
        assert_eq!(callers.len(), 2, "both callers discovered: {callers:?}");

        let mut changed = vec![core_path];
        changed.extend(callers);
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("caller-delta update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");
        let (inc_nodes, inc_edges, inc_indeg, inc_unres) = dump_data(&db_inc);
        let (full_nodes, full_edges, full_indeg, full_unres) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes match a full rebuild");
        assert_eq!(inc_edges, full_edges, "edges match a full rebuild");
        assert_eq!(inc_indeg, full_indeg, "in-degree matches a full rebuild");
        assert_eq!(inc_unres, full_unres, "unresolved_calls match a full rebuild");
        assert!(
            !inc_nodes.iter().any(|n| n.contains("method/common/Ядро/М")),
            "removed method node gone: {inc_nodes:?}"
        );
    }

    /// An idle handler resolves to the only global common module that exports its name, so the
    /// module that attaches it is reprojected whichever global module gains or loses the export.
    /// The handler declared beside the call is the control: that case never needed a reference.
    #[test]
    fn caller_delta_update_matches_full_rebuild_for_an_idle_handler_of_a_global_module() {
        const WITH: &str =
            "&НаКлиенте\nПроцедура М() Экспорт КонецПроцедуры\nПроцедура Тик() Экспорт КонецПроцедуры";
        const WITHOUT: &str = "&НаКлиенте\nПроцедура М() Экспорт КонецПроцедуры";
        const ATTACH: &str =
            "&НаКлиенте\nПроцедура Шаг() Экспорт\nПодключитьОбработчикОжидания(\"Тик\", 1);\nКонецПроцедуры";
        const ATTACH_OWN: &str =
            "&НаКлиенте\nПроцедура Шаг() Экспорт\nПодключитьОбработчикОжидания(\"Тик\", 1);\nКонецПроцедуры\n\
             Процедура Тик() Экспорт КонецПроцедуры";
        // (bodies of the two global modules before, module that changes, its new body, target)
        type Case =
            (&'static str, [&'static str; 2], &'static str, &'static str, Option<&'static str>);
        let cases: [Case; 4] = [
            ("the first exporter appears", [WITHOUT, WITHOUT], "Первый", WITH, Some("Первый")),
            ("a second exporter appears", [WITH, WITHOUT], "Второй", WITH, None),
            ("one of two exporters goes", [WITH, WITH], "Второй", WITHOUT, Some("Первый")),
            ("the caller gets its own", [WITHOUT, WITHOUT], "Форма", ATTACH_OWN, Some("Форма")),
        ];
        for (what, [first, second], edited, body, target) in cases {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(root, "Форма", false, ATTACH);
            for (name, body) in [("Первый", first), ("Второй", second)] {
                write_common_module(root, name, false, body);
                let descriptor = format!("CommonModules/{name}.xml");
                let xml = std::fs::read_to_string(root.join(&descriptor)).unwrap();
                write(root, &descriptor, &xml.replace("<Global>false<", "<Global>true<"));
            }
            let meta = crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            };
            let db_pre = root.join(".build/pre.db");
            fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
            build_whole_graph(root, &db_pre, 1, &meta).expect("pre build");

            write(root, &format!("CommonModules/{edited}/Ext/Module.bsl"), body);
            let path =
                root.join(format!("CommonModules/{edited}/Ext/Module.bsl")).canonicalize().unwrap();
            let key = path.to_string_lossy().into_owned();
            let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&path)).unwrap();
            let project = crate::graph::ProjectSnapshot::load(root);
            let mut changed = crate::graph_db::caller_delta_plan(
                &db_pre,
                &[(key.as_str(), profiles.get(&key).unwrap())],
                project.search_roots.as_ref(),
            )
            .unwrap()
            .expect("the caller is found by reference, without a full rebuild");
            changed.push(path);

            let db_inc = root.join(".build/inc.db");
            update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta).unwrap();
            let db_full = root.join(".build/full.db");
            build_whole_graph(root, &db_full, 1, &meta).expect("full rebuild");
            let incremental = dump_data(&db_inc);
            assert_eq!(incremental, dump_data(&db_full), "{what}");

            let handlers: Vec<&String> =
                incremental.1.iter().filter(|edge| edge.contains("idle_handler")).collect();
            match target {
                Some(module) => assert!(
                    handlers.len() == 1
                        && handlers[0].contains(&format!("method/common/{module}/Тик")),
                    "{what}: {handlers:?}"
                ),
                None => assert!(handlers.is_empty(), "{what}: {handlers:?}"),
            }
        }
    }

    #[test]
    fn caller_delta_update_handles_idle_handler_extension_shadowing_casing_and_nul() {
        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let make_global = |base: &Path, name: &str| {
            let descriptor = format!("CommonModules/{name}.xml");
            let xml = std::fs::read_to_string(base.join(&descriptor)).unwrap();
            write(base, &descriptor, &xml.replace("<Global>false<", "<Global>true<"));
        };

        // 1. Extension overlay priority shadowing: base empty, ext exports Тик -> base adds
        // non-export Тик (drops edge) -> base adds export Тик (switches to base) -> base removes
        // Тик (restores ext).
        {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(root, "Сервер", false, "");
            make_global(root, "Сервер");

            let ext = root.join("cfe/Расш");
            std::fs::create_dir_all(&ext).unwrap();
            std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
            declare_scoped_extension(root, "Расш", "cfe/Расш");
            write_common_module(
                &ext,
                "Сервер",
                false,
                "&НаКлиенте\nПроцедура Тик() Экспорт КонецПроцедуры",
            );
            make_global(&ext, "Сервер");
            write_common_module(
                &ext,
                "Вызов",
                false,
                "&НаКлиенте\nПроцедура Т() Экспорт\nПодключитьОбработчикОжидания(\"Тик\", 1);\nКонецПроцедуры",
            );

            let mut db_prev = root.join(".build/step0.db");
            fs::create_dir_all(db_prev.parent().unwrap()).unwrap();
            build_whole_graph(root, &db_prev, 1, &meta).expect("pre build");
            let (_, edges0, _, _) = dump_data(&db_prev);
            assert!(
                edges0.iter().any(|e| e.contains("idle_handler")
                    && e.contains("method/ext/Расш/common/Сервер/Тик")),
                "initial edge points to extension body: {edges0:?}"
            );

            let base_path = root.join("CommonModules/Сервер/Ext/Module.bsl");
            for (step, body, expected) in [
                (1, "&НаКлиенте\nПроцедура Тик() КонецПроцедуры", None),
                (
                    2,
                    "&НаКлиенте\nПроцедура Тик() Экспорт КонецПроцедуры",
                    Some("method/common/Сервер/Тик"),
                ),
                (3, "", Some("method/ext/Расш/common/Сервер/Тик")),
            ] {
                write(root, "CommonModules/Сервер/Ext/Module.bsl", body);
                let canonical = base_path.canonicalize().unwrap();
                let key = canonical.to_string_lossy().into_owned();
                let profiles =
                    recompute_profiles_for_test(root, std::slice::from_ref(&canonical)).unwrap();
                let project = crate::graph::ProjectSnapshot::load(root);
                let mut changed = crate::graph_db::caller_delta_plan(
                    &db_prev,
                    &[(key.as_str(), profiles.get(&key).unwrap())],
                    project.search_roots.as_ref(),
                )
                .unwrap()
                .expect("shadowing transition must plan incrementally");
                changed.push(canonical);

                let db_inc = root.join(format!(".build/inc{step}.db"));
                update_bodies_for_test(root, &db_prev, &db_inc, &changed, 1, &meta).unwrap();
                let db_full = root.join(format!(".build/full{step}.db"));
                build_whole_graph(root, &db_full, 1, &meta).expect("full rebuild");
                let inc = dump_data(&db_inc);
                assert_eq!(inc, dump_data(&db_full), "shadowing step {step}");
                let handlers: Vec<&String> =
                    inc.1.iter().filter(|e| e.contains("idle_handler")).collect();
                match expected {
                    Some(target) => assert!(
                        handlers.len() == 1 && handlers[0].contains(target),
                        "step {step}: {handlers:?}"
                    ),
                    None => assert!(handlers.is_empty(), "step {step}: {handlers:?}"),
                }
                db_prev = db_inc;
            }
        }

        // 2. Bodiless global module gaining a .bsl without the handler keeps unresolved_calls
        // identical to a full rebuild; Greek final sigma ΟΣ/οσ resolves incrementally; NUL byte
        // in handler literal never enters unresolved_calls.
        {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(
                root,
                "Форма",
                false,
                "&НаКлиенте\nПроцедура Шаг() Экспорт\n\
                 ПодключитьОбработчикОжидания(\"ΟΣ\", 1);\n\
                 ПодключитьОбработчикОжидания(\"А\0Б\", 1);\n\
                 Оп = Новый ОписаниеОповещения(\"А\0Б\", Первый);\n\
                 КонецПроцедуры",
            );
            write_common_module(
                root,
                "Первый",
                false,
                "&НаКлиенте\nПроцедура М() Экспорт КонецПроцедуры",
            );
            make_global(root, "Первый");
            write_common_module(root, "С", false, "");
            make_global(root, "С");
            std::fs::remove_file(root.join("CommonModules/С/Ext/Module.bsl")).unwrap();

            let db_pre = root.join(".build/pre.db");
            fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
            build_whole_graph(root, &db_pre, 1, &meta).expect("pre build");
            {
                let conn = rusqlite::Connection::open(&db_pre).unwrap();
                let mut stmt = conn.prepare("SELECT method_lower FROM unresolved_calls").unwrap();
                let methods: Vec<String> = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                assert!(
                    methods.iter().all(|m| !m.contains('\0')),
                    "NUL handler must never enter raw unresolved_calls: {methods:?}"
                );
            }

            // Creating body of bodiless global С without ΟΣ matches full rebuild.
            write(
                root,
                "CommonModules/С/Ext/Module.bsl",
                "&НаКлиенте\nПроцедура Другая() Экспорт КонецПроцедуры",
            );
            let c_path = root.join("CommonModules/С/Ext/Module.bsl").canonicalize().unwrap();
            let c_key = c_path.to_string_lossy().into_owned();
            let profiles =
                recompute_profiles_for_test(root, std::slice::from_ref(&c_path)).unwrap();
            let project = crate::graph::ProjectSnapshot::load(root);
            let mut changed = crate::graph_db::caller_delta_plan(
                &db_pre,
                &[(c_key.as_str(), profiles.get(&c_key).unwrap())],
                project.search_roots.as_ref(),
            )
            .unwrap()
            .expect("bodiless global body creation plans cleanly");
            changed.push(c_path);
            let db_inc1 = root.join(".build/inc1.db");
            update_bodies_for_test(root, &db_pre, &db_inc1, &changed, 1, &meta).unwrap();
            let db_full1 = root.join(".build/full1.db");
            build_whole_graph(root, &db_full1, 1, &meta).expect("full rebuild 1");
            assert_eq!(dump_data(&db_inc1), dump_data(&db_full1), "bodiless global body added");

            // Case-renaming Первый -> ПЕРВЫЙ and exporting οσ resolves ΟΣ via folded scope +
            // per-char folding (matching NormName).
            let old_first =
                root.join("CommonModules/Первый/Ext/Module.bsl").canonicalize().unwrap();
            let old_key = old_first.to_string_lossy().into_owned();
            std::fs::rename(root.join("CommonModules/Первый"), root.join("CommonModules/ПЕРВЫЙ"))
                .unwrap();
            write(
                root,
                "CommonModules/ПЕРВЫЙ/Ext/Module.bsl",
                "&НаКлиенте\nПроцедура М() Экспорт КонецПроцедуры\nПроцедура οσ() Экспорт КонецПроцедуры",
            );
            let new_first =
                root.join("CommonModules/ПЕРВЫЙ/Ext/Module.bsl").canonicalize().unwrap();
            let new_key = new_first.to_string_lossy().into_owned();
            let profiles =
                recompute_profiles_for_test(root, std::slice::from_ref(&new_first)).unwrap();
            let removed = crate::graph_db::ModuleProfile::removed();
            let project = crate::graph::ProjectSnapshot::load(root);
            let mut changed = crate::graph_db::caller_delta_plan(
                &db_inc1,
                &[
                    (old_key.as_str(), &removed),
                    (new_key.as_str(), profiles.get(&new_key).unwrap()),
                ],
                project.search_roots.as_ref(),
            )
            .unwrap()
            .expect("case rename + Greek sigma export plans incrementally");
            assert!(
                changed.iter().any(|p| p.ends_with("CommonModules/Форма/Ext/Module.bsl")),
                "Форма must be selected for reprojection: {changed:?}"
            );
            changed.push(old_first);
            changed.push(new_first);
            let db_inc2 = root.join(".build/inc2.db");
            update_bodies_for_test(root, &db_inc1, &db_inc2, &changed, 1, &meta).unwrap();
            let db_full2 = root.join(".build/full2.db");
            build_whole_graph(root, &db_full2, 1, &meta).expect("full rebuild 2");
            let inc2 = dump_data(&db_inc2);
            assert_eq!(inc2, dump_data(&db_full2), "case rename + Greek sigma");
            assert!(
                inc2.1
                    .iter()
                    .any(|e| e.contains("idle_handler") && e.contains("method/common/ПЕРВЫЙ/οσ")),
                "Greek sigma idle_handler resolved: {:?}",
                inc2.1
            );
        }

        // 3. Unresolved ScheduledJob handler with final Greek sigma ΟΣ uses the same per-char
        // normalization as ModuleProfile, so exporting ΟΣ falls back to a full rebuild.
        {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(root, "М", true, "Процедура ΟΣ() КонецПроцедуры");
            write(
                root,
                "ScheduledJobs/Регл.xml",
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><ScheduledJob uuid="22222222-2222-4222-8222-222222222209"><Properties><Name>Регл</Name><MethodName>CommonModule.М.ΟΣ</MethodName><Predefined>true</Predefined><Use>true</Use></Properties></ScheduledJob></MetaDataObject>"#,
            );
            let db_pre = root.join(".build/pre.db");
            fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
            build_whole_graph(root, &db_pre, 1, &meta).expect("pre build");

            write(root, "CommonModules/М/Ext/Module.bsl", "Процедура ΟΣ() Экспорт КонецПроцедуры");
            let m_path = root.join("CommonModules/М/Ext/Module.bsl").canonicalize().unwrap();
            let m_key = m_path.to_string_lossy().into_owned();
            let profiles =
                recompute_profiles_for_test(root, std::slice::from_ref(&m_path)).unwrap();
            let project = crate::graph::ProjectSnapshot::load(root);
            let plan = crate::graph_db::caller_delta_plan(
                &db_pre,
                &[(m_key.as_str(), profiles.get(&m_key).unwrap())],
                project.search_roots.as_ref(),
            )
            .unwrap();
            assert!(
                plan.is_none(),
                "unresolved XML ScheduledJob handler with ΟΣ must force full rebuild on export"
            );
        }
    }

    /// IB-3b: ADDING an exported method must reproject the callers whose previously-
    /// unresolved `Ядро.Новый()` now resolves — found via the `unresolved_calls`
    /// reverse index, not `edges_to`. Byte-identical to a full rebuild.
    #[test]
    fn caller_delta_update_matches_full_rebuild_on_method_addition() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Ядро", true, "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры");
        // Алиса calls Ядро.Новый, which does not exist yet → unresolved (no stored edge).
        write_common_module(
            root,
            "Алиса",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nЯдро.Новый();\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // The build recorded Алиса's unresolved call to Ядро.Новый, and stored no edge.
        let (_, pre_edges, _, pre_unres) = dump_data(&db_pre);
        assert!(
            pre_unres.iter().any(|u| u.contains("common/ядро") && u.contains("новый")),
            "unresolved call recorded: {pre_unres:?}"
        );
        assert!(
            !pre_edges.iter().any(|e| e.contains("method/common/Ядро/Новый")),
            "no edge to the not-yet-existing method"
        );

        // Add Ядро.Новый exported.
        write(
            root,
            "CommonModules/Ядро/Ext/Module.bsl",
            "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры\nПроцедура Новый() Экспорт КонецПроцедуры",
        );
        let core_path = root.join("CommonModules/Ядро/Ext/Module.bsl").canonicalize().unwrap();
        let core_key = core_path.to_string_lossy().into_owned();
        let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&core_path)).unwrap();
        let profile = profiles.get(&core_key).unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let callers = crate::graph_db::caller_delta_plan(
            &db_pre,
            &[(core_key.as_str(), profile)],
            project.search_roots.as_ref(),
        )
        .unwrap()
        .expect("addition is eligible via the unresolved index");
        // Алиса is found through the reverse index (it has no stored edge into Ядро).
        assert_eq!(callers.len(), 1, "the unresolved caller is discovered: {callers:?}");

        let mut changed = vec![core_path];
        changed.extend(callers);
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("caller-delta update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");
        let (inc_nodes, inc_edges, inc_indeg, inc_unres) = dump_data(&db_inc);
        let (full_nodes, full_edges, full_indeg, full_unres) = dump_data(&db_full);
        assert_eq!(inc_nodes, full_nodes, "nodes match a full rebuild");
        assert_eq!(inc_edges, full_edges, "edges match a full rebuild");
        assert_eq!(inc_indeg, full_indeg, "in-degree matches a full rebuild");
        assert_eq!(inc_unres, full_unres, "unresolved_calls match a full rebuild");
        assert!(
            inc_edges.iter().any(|e| e.contains("method/common/Ядро/Новый")),
            "the newly-resolving caller's edge appears: {inc_edges:?}"
        );
        assert!(
            !inc_unres.iter().any(|u| u.contains("common/Ядро") && u.contains("новый")),
            "the resolved call is no longer in the unresolved index: {inc_unres:?}"
        );
    }

    /// The published graph must not depend on how the build was batched. A body whose
    /// bytes could not be read is registered as unreadable only by the batch that read
    /// it, so a caller in another batch asks a database that never heard of that file
    /// and is told "readable" — after which a lower-priority body answers for the one
    /// nobody could read. The barrier therefore has to travel with the index, which
    /// every batch shares, not with the per-batch database.
    ///
    /// Batch size 1 puts every module in its own database, which is the whole point:
    /// with the caller and the unread base together the case hides.
    #[test]
    fn a_cross_batch_unread_base_body_still_bars_the_extension_from_answering() {
        fn build_and_dump(base_body_unreadable: bool) -> Vec<String> {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
            write_common_module(
                root,
                "Сервер",
                true,
                "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
            );

            // The extension adopts Сервер (a second body of the same module) and calls
            // it from a module of its own — common modules are extension-private, so
            // the caller has to live inside the extension to see both bodies.
            let ext = root.join("cfe/Расш");
            std::fs::create_dir_all(&ext).unwrap();
            std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
            declare_scoped_extension(root, "Расш", "cfe/Расш");
            write_common_module(
                &ext,
                "Сервер",
                true,
                "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
            );
            write_common_module(
                &ext,
                "Вызов",
                true,
                "&НаСервере\nПроцедура Т() Экспорт\nСервер.П();\nКонецПроцедуры",
            );

            if base_body_unreadable {
                fs::write(root.join("CommonModules/Сервер/Ext/Module.bsl"), [0xff, 0xfe]).unwrap();
            }

            let meta = crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            };
            let db = root.join(".build/graph.db");
            fs::create_dir_all(db.parent().unwrap()).unwrap();
            build_whole_graph(root, &db, 1, &meta).expect("build");
            let (_, edges, _, _) = dump_data(&db);
            edges
        }

        // Control: with every body readable the call resolves, so the absence below is
        // the barrier speaking and not a fixture that never resolved anything.
        let control = build_and_dump(false);
        assert!(
            control.iter().any(|e| e.contains("method/common/Сервер/П")),
            "control: a readable base body must resolve the call: {control:?}"
        );

        let unread = build_and_dump(true);
        assert!(
            !unread.iter().any(|e| e.contains("common/Сервер/П")),
            "a body behind an unread one must not answer for it, whatever the batching: {unread:?}"
        );
    }

    #[test]
    fn incremental_patch_preserves_sibling_root_dynamic_completeness_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        let body = "&НаСервере\nПроцедура П(Х, Имя) Экспорт\n    Х.Вызвать();\n    Т = \"ВЫБРАТЬ * ИЗ \" + Имя;\nКонецПроцедуры\n";
        write_common_module(root, "Сервер", true, body);

        let ext = root.join("cfe/Расш");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
        declare_scoped_extension(root, "Расш", "cfe/Расш");
        write_common_module(&ext, "Сервер", true, body);

        let meta = crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db = root.join(".build/graph.db");
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        build_whole_graph(root, &db, 4, &meta).expect("build");

        let conn = rusqlite::Connection::open(&db).unwrap();
        let dq_base_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_queries WHERE node_id = 'method/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dq_ext_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_queries WHERE node_id = 'method/ext/Расш/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dc_base_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_calls WHERE caller_id = 'method/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dc_ext_before: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_calls WHERE caller_id = 'method/ext/Расш/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dq_base_before, 1, "base root must record its dynamic_queries row");
        assert_eq!(dq_ext_before, 1, "extension root must record its dynamic_queries row");
        assert_eq!(dc_base_before, 1, "base root must record its dynamic_calls row");
        assert_eq!(dc_ext_before, 1, "extension root must record its dynamic_calls row");
        drop(conn);

        // Clear only the base root's body while keeping the signature identical.
        let base_file = root.join("CommonModules/Сервер/Ext/Module.bsl");
        fs::write(&base_file, "&НаСервере\nПроцедура П(Х, Имя) Экспорт\nКонецПроцедуры\n").unwrap();
        let patched = root.join(".build/graph-patched.db");
        update_bodies_for_test(root, &db, &patched, &[base_file], 4, &meta)
            .expect("incremental patch");

        let conn = rusqlite::Connection::open(&patched).unwrap();
        let dq_base_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_queries WHERE node_id = 'method/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dq_ext_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_queries WHERE node_id = 'method/ext/Расш/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dc_base_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_calls WHERE caller_id = 'method/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let dc_ext_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM dynamic_calls WHERE caller_id = 'method/ext/Расш/common/Сервер/П'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(dq_base_after, 0, "cleared base root dynamic_queries row must be removed");
        assert_eq!(dq_ext_after, 1, "extension root's dynamic_queries row must survive base patch");
        assert_eq!(dc_base_after, 0, "cleared base root dynamic_calls row must be removed");
        assert_eq!(dc_ext_after, 1, "extension root's dynamic_calls row must survive base patch");
    }

    /// A body crossing the readable↔unread barrier changes how OTHER modules' calls
    /// resolve — calls that resolve into a SIBLING body of the same common module, in
    /// another file entirely. Nothing in the stored graph ties those callers to this
    /// file, so the body-only fast path cannot widen its delta to reach them and must
    /// decline outright. Its own signature hash has to move too, or the transition is
    /// never even offered to the plan: an empty readable body and an unread one declare
    /// exactly the same nothing.
    #[test]
    fn an_incremental_unread_transition_declines_the_body_only_fast_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        // Readable but empty: the call falls through to the extension body.
        write_common_module(root, "Сервер", true, "");

        let ext = root.join("cfe/Расш");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
        declare_scoped_extension(root, "Расш", "cfe/Расш");
        write_common_module(
            &ext,
            "Сервер",
            true,
            "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
        );
        write_common_module(
            &ext,
            "Вызов",
            true,
            "&НаСервере\nПроцедура Т() Экспорт\nСервер.П();\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 2, &meta()).expect("pre build");
        let (_, pre_edges, _, _) = dump_data(&db_pre);
        assert!(
            pre_edges.iter().any(|e| e.contains("method/ext/Расш/common/Сервер/П")),
            "control: while the base body is readable the call resolves: {pre_edges:?}"
        );

        // The base body stops being readable. Its declarations do not change — it had
        // none — so only the barrier moves.
        let base_body = root.join("CommonModules/Сервер/Ext/Module.bsl");
        fs::write(&base_body, [0xff, 0xfe]).unwrap();

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 2, &meta()).expect("full rebuild");
        let (_, full_edges, _, _) = dump_data(&db_full);
        assert!(
            !full_edges.iter().any(|e| e.contains("common/Сервер/П")),
            "control: a full rebuild bars the call once the base body is unread: {full_edges:?}"
        );

        // The caller that must change is `Вызов`, whose edge points at the EXTENSION
        // body's node — nothing in the stored graph connects it to this file, so the
        // body-only fast path has no way to widen its delta and must decline.
        let canonical = base_body.canonicalize().unwrap();
        let key = canonical.to_string_lossy().into_owned();
        let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&canonical)).unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let plan = crate::graph_db::caller_delta_plan(
            &db_pre,
            &[(key.as_str(), profiles.get(&key).unwrap())],
            project.search_roots.as_ref(),
        )
        .unwrap();
        assert!(
            plan.is_none(),
            "a body crossing the unread barrier is not eligible for the body-only path: {plan:?}"
        );
    }

    /// Healing a body lifts the barrier, and the calls that were barred resolve into a
    /// SIBLING body of the same common module — so the healed file's own declarations
    /// say nothing about who has to be reprojected. Looking for callers by the names
    /// this file newly exports finds none of them when the disputed method is declared
    /// next door; they have to be found by the module SCOPE they were barred from.
    #[test]
    fn healing_a_body_reprojects_callers_barred_into_a_sibling_body() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Сервер", true, "");

        let ext = root.join("cfe/Расш");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("Configuration.xml"), "<Configuration/>").unwrap();
        declare_scoped_extension(root, "Расш", "cfe/Расш");
        write_common_module(
            &ext,
            "Сервер",
            true,
            "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
        );
        write_common_module(
            &ext,
            "Вызов",
            true,
            "&НаСервере\nПроцедура Т() Экспорт\nСервер.П();\nКонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let base_body = root.join("CommonModules/Сервер/Ext/Module.bsl");
        fs::write(&base_body, [0xff, 0xfe]).unwrap();

        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 2, &meta()).expect("pre build");
        let (_, pre_edges, _, _) = dump_data(&db_pre);
        assert!(
            !pre_edges.iter().any(|e| e.contains("common/Сервер/П")),
            "control: the barrier holds while the base body is unread: {pre_edges:?}"
        );

        // Healed, and it declares nothing at all — least of all the disputed П.
        fs::write(&base_body, "").unwrap();
        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 2, &meta()).expect("full rebuild");
        let (_, full_edges, _, _) = dump_data(&db_full);
        assert!(
            full_edges.iter().any(|e| e.contains("method/ext/Расш/common/Сервер/П")),
            "control: a full rebuild resolves the call once the barrier lifts: {full_edges:?}"
        );

        let canonical = base_body.canonicalize().unwrap();
        let key = canonical.to_string_lossy().into_owned();
        let expected_file_key = crate::graph::ProjectSnapshot::load(root)
            .search_roots
            .as_ref()
            .and_then(|roots| roots.key_of_path(&canonical))
            .expect("the test project assigns the unread module to a root");

        // The plan matches the recorded unread paths against these very keys, verbatim.
        // Pin that they are one spelling: the comparison is only sound because both
        // sides come from the same scanned canonical path, and this is the assertion
        // that would notice either producer starting to normalise.
        let recorded = {
            let conn = rusqlite::Connection::open(&db_pre).unwrap();
            crate::graph_db::read_unread_paths(&conn)
        };
        assert!(
            recorded.contains(&expected_file_key),
            "the artefact records the unread body under the same spelling the plan is keyed by: \
             {recorded:?} vs {key}"
        );

        let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&canonical)).unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let plan = crate::graph_db::caller_delta_plan(
            &db_pre,
            &[(key.as_str(), profiles.get(&key).unwrap())],
            project.search_roots.as_ref(),
        )
        .unwrap();
        // Insisting on `Some` is the point. A full rebuild (`None`) would also publish
        // the right graph, so accepting it would let the scope lookup rot away unnoticed
        // — the gate would pass on a build that simply gave up.
        let callers = plan.expect("healing keeps the body-only fast path, it does not decline it");
        assert!(
            callers.iter().any(|p| p.to_string_lossy().contains("Вызов")),
            "the caller barred into the sibling body must be reprojected: {callers:?}"
        );
    }

    /// A target whose body could not be read at build time still owes its callers a
    /// reverse reference. Name resolution refuses to conclude anything about an unread
    /// module — correctly — but if that refusal also erases the reference, then healing
    /// the body reprojects nobody: `caller_delta_plan` finds no callers, and the
    /// incremental graph is published as current while missing an edge the full rebuild
    /// has. The batch size is 2 so the target shares its database with the caller;
    /// across batches an unregistered file answers "readable" and the case hides.
    #[test]
    fn caller_delta_update_heals_a_target_that_was_unread_at_build_time() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Ядро", true, "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры");
        write_common_module(
            root,
            "Алиса",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт\nЯдро.Новый();\nКонецПроцедуры",
        );
        // Two bytes `read_to_string` refuses under any UID — the stand does not depend
        // on permissions, which root ignores.
        fs::write(root.join("CommonModules/Ядро/Ext/Module.bsl"), [0xff, 0xfe]).unwrap();

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 2, &meta()).expect("pre build");

        // Heal the body, exporting the method the caller was already asking for.
        write(
            root,
            "CommonModules/Ядро/Ext/Module.bsl",
            "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры\nПроцедура Новый() Экспорт КонецПроцедуры",
        );
        let core_path = root.join("CommonModules/Ядро/Ext/Module.bsl").canonicalize().unwrap();
        let core_key = core_path.to_string_lossy().into_owned();
        let profiles = recompute_profiles_for_test(root, std::slice::from_ref(&core_path)).unwrap();
        let profile = profiles.get(&core_key).unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let callers = crate::graph_db::caller_delta_plan(
            &db_pre,
            &[(core_key.as_str(), profile)],
            project.search_roots.as_ref(),
        )
        .unwrap()
        .expect("addition is eligible via the unresolved index");
        assert_eq!(callers.len(), 1, "the caller of the healed body is discovered: {callers:?}");

        let mut changed = vec![core_path];
        changed.extend(callers);
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 2, &meta())
            .expect("caller-delta update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 2, &meta()).expect("full rebuild");
        let (_, inc_edges, _, _) = dump_data(&db_inc);
        let (_, full_edges, _, _) = dump_data(&db_full);
        assert_eq!(inc_edges, full_edges, "edges match a full rebuild");
        assert!(
            inc_edges.iter().any(|e| e.contains("method/common/Ядро/Новый")),
            "the edge into the healed body appears: {inc_edges:?}"
        );
    }

    /// A body-only edit that ADDS an unresolved call must refresh the reverse index
    /// (so a later addition of that method finds this caller), byte-identically to a
    /// full rebuild.
    #[test]
    fn incremental_body_edit_refreshes_unresolved_index() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Ядро", true, "&НаСервере\nПроцедура М() Экспорт КонецПроцедуры");
        write_common_module(
            root,
            "Алиса",
            true,
            "&НаСервере\nПроцедура ШагА() Экспорт КонецПроцедуры",
        );

        let meta = || crate::graph_db::GraphMeta {
            revision: 1,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: 0,
            built_at: "t".to_string(),
            publication_id: "test-1".to_owned(),
        };
        let db_pre = root.join(".build/pre.db");
        fs::create_dir_all(db_pre.parent().unwrap()).unwrap();
        build_whole_graph(root, &db_pre, 1, &meta()).expect("pre build");

        // Body-only edit (ШагА signature unchanged): add a call to the missing Ядро.Завтра.
        write(
            root,
            "CommonModules/Алиса/Ext/Module.bsl",
            "&НаСервере\nПроцедура ШагА() Экспорт\nЯдро.Завтра();\nКонецПроцедуры",
        );
        let changed = vec![root.join("CommonModules/Алиса/Ext/Module.bsl").canonicalize().unwrap()];
        let db_inc = root.join(".build/inc.db");
        update_bodies_for_test(root, &db_pre, &db_inc, &changed, 1, &meta())
            .expect("body-only update");

        let db_full = root.join(".build/full.db");
        build_whole_graph(root, &db_full, 1, &meta()).expect("full rebuild");
        let (_, _, _, inc_unres) = dump_data(&db_inc);
        let (_, _, _, full_unres) = dump_data(&db_full);
        assert!(
            inc_unres.iter().any(|u| u.contains("common/ядро") && u.contains("завтра")),
            "the newly-added unresolved call is indexed: {inc_unres:?}"
        );
        assert_eq!(inc_unres, full_unres, "unresolved_calls match a full rebuild");
    }

    /// `classify_changes` sorts each modified/added/removed file into the right
    /// bucket, and `.xml` drift is flagged for the (forced) full-rebuild path.
    #[test]
    fn classify_changes_buckets_add_remove_modify_and_flags_xml() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);

        let out = graph_db_path(root);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_whole_graph(
            root,
            &out,
            1,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .expect("graph database builds");
        let project = crate::graph::ProjectSnapshot::load(root);
        let stored = read_stored_fingerprints_with_roots(&out);

        // Modify one body, add a new module, remove an existing one.
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт Возврат 1; КонецФункции",
        );
        write_common_module(
            root,
            "Новый",
            true,
            "&НаСервере\nПроцедура П() Экспорт КонецПроцедуры",
        );
        fs::remove_file(root.join("CommonModules/Клиент/Ext/Module.bsl")).unwrap();

        let diff = classify_changes_with_roots(
            &stored,
            &scan_file_stats(root),
            project.search_roots.as_ref(),
        )
        .unwrap();
        assert!(!diff.is_empty());

        let ends = |v: &[String], suffix: &str| {
            v.iter().filter(|p| p.replace('\\', "/").ends_with(suffix)).count()
        };
        assert_eq!(ends(&diff.modified, "Сервер/Ext/Module.bsl"), 1, "edited body is modified");
        assert_eq!(ends(&diff.added, "Новый/Ext/Module.bsl"), 1, "new body is added");
        // The new module also drops a new `.xml` descriptor → metadata drift.
        assert_eq!(ends(&diff.added, "Новый.xml"), 1, "new descriptor is added");
        assert_eq!(ends(&diff.removed, "Клиент/Ext/Module.bsl"), 1, "deleted body is removed");
        assert!(diff.touches_metadata(), "an added .xml descriptor forces the full-rebuild path");

        // A modified-only `.bsl` (no add/remove, no `.xml`) does NOT flag metadata.
        let body_only = WorkspaceDiff {
            added: vec![],
            removed: vec![],
            modified: vec!["/cfg/SomeModule/Ext/Module.bsl".to_string()],
        };
        assert!(!body_only.touches_metadata(), "a body-only change does not touch metadata");
    }

    #[test]
    fn external_change_paths_log_with_root_identity_and_relative_file_path() {
        let workspace = stdx::test_temp::tempdir().unwrap();
        let configuration = workspace.path().join("src/cf");
        fs::create_dir_all(&configuration).unwrap();
        let external = stdx::test_temp::tempdir().unwrap();
        // Assembled by component: a stored key resolves back to a host path, and a mixed
        // spelling of the same file (host and `/` separators together) would not equal it.
        let external_file = ["CommonModules", "Ext", "Ext", "Module.bsl"]
            .iter()
            .fold(external.path().to_path_buf(), |path, part| path.join(part));
        fs::create_dir_all(external_file.parent().unwrap()).unwrap();
        fs::write(&external_file, "&НаСервере\nПроцедура Внешняя() КонецПроцедуры").unwrap();
        let (roots, rejected) = bsl_search::WorkspaceRoots::build(
            workspace.path(),
            &configuration,
            &[external.path().to_path_buf()],
        );
        assert!(rejected.is_empty());

        let external_path = external_file.to_string_lossy().into_owned();
        let before = FileStat::for_test(&external_path, 1, 1);
        let key = before.key(&roots).expect("registered external root key");
        let stored =
            std::collections::HashMap::from([(key.clone(), before.persisted_content_hash())]);
        let changed = FileStat::for_test(&external_path, 2, 1);
        let modified = classify_changes_with_roots(&stored, &[changed], Some(&roots)).unwrap();
        let removed = classify_changes_with_roots(&stored, &[], Some(&roots)).unwrap();
        assert_eq!(modified.modified.as_slice(), std::slice::from_ref(&external_path));
        let expected_removed = roots.resolve_walked(&key).unwrap().to_string_lossy().into_owned();
        assert_eq!(removed.removed, [expected_removed]);

        let config_removed = classify_changes_with_roots(
            &std::collections::HashMap::from([(
                bsl_search::FileKey::configuration("M.bsl"),
                [0; 32],
            )]),
            &[],
            Some(&roots),
        )
        .unwrap();
        assert_eq!(
            relative_event_path(
                Path::new(&config_removed.removed[0]),
                workspace.path(),
                Some(&roots),
            ),
            "src/cf/M.bsl",
            "removed configuration files keep their workspace-relative event path"
        );

        let expected = format!("{}/{}", key.root_id, key.path);
        assert_eq!(
            relative_event_path(Path::new(&modified.modified[0]), workspace.path(), Some(&roots)),
            expected
        );
        assert_eq!(
            relative_event_path(Path::new(&removed.removed[0]), workspace.path(), Some(&roots)),
            expected
        );
        assert_eq!(
            relative_event_path(
                &configuration.join("Catalogs/Товары.xml"),
                workspace.path(),
                Some(&roots)
            ),
            "src/cf/Catalogs/Товары.xml",
            "paths under the workspace keep their existing relative spelling"
        );
        let unregistered = stdx::test_temp::tempdir().unwrap();
        assert_eq!(
            relative_event_path(
                &unregistered.path().join("secret/Module.bsl"),
                workspace.path(),
                Some(&roots)
            ),
            "<unregistered>",
            "unknown event paths never fall back to their absolute spelling"
        );
    }

    /// End-to-end: a signature change (method removal) drifts the workspace, and the
    /// reload takes the caller-delta path — bumping the generation and serving a graph
    /// where the removed method (and its caller's edge) is gone.
    #[test]
    fn drift_with_signature_change_reloads_via_caller_delta() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(
            root,
            "Ядро",
            true,
            "&НаСервере\nФункция Цель() Экспорт КонецФункции\nФункция Прочее() Экспорт КонецФункции",
        );
        write_common_module(
            root,
            "Вызов",
            true,
            "&НаСервере\nПроцедура Звать() Экспорт\nЯдро.Цель();\nКонецПроцедуры",
        );

        let mut graph = GraphState::for_workspace(root.to_path_buf());
        graph.drift_interval = Duration::ZERO;
        graph.ensure_loading();
        wait_ready(&graph);

        let snap1 = graph.snapshot().expect("ready");
        assert!(snap1
            .graph
            .node("method/common/Ядро/Цель", ide::GraphDetail::Names, None)
            .unwrap()
            .is_ok());

        // Remove Ядро.Цель — a caller-delta-safe signature change.
        write(
            root,
            "CommonModules/Ядро/Ext/Module.bsl",
            "&НаСервере\nФункция Прочее() Экспорт КонецФункции",
        );
        let drifted = graph.freshness(&snap1);
        assert!(drifted.stale, "removal drifts the workspace");
        // Returned, so the reload's installation need not wait for it.
        drop(snap1);

        // The caller-delta reload publishes generation 2 with the method gone.
        wait_until_within(
            &graph,
            test_utils::wait::hang_guard(Duration::from_secs(2)),
            "the caller-delta reload to publish generation 2",
            || graph.snapshot().is_some_and(|snap| snap.generation == 2),
        );
        let snap2 = graph.snapshot().expect("the caller-delta reload published");
        assert!(
            snap2
                .graph
                .node("method/common/Ядро/Цель", ide::GraphDetail::Names, None)
                .unwrap()
                .is_err(),
            "removed method no longer resolves after caller-delta reload"
        );
        // The caller's edge into the removed method is gone (Вызов has no out-edges now).
        let overview = snap2.graph.overview(10, None).expect("overview");
        assert_eq!(overview.edges, 0, "the caller's edge to the removed method vanished");
    }

    /// The straightforward sequential scan the parallel per-directory version replaces:
    /// canonicalise every file individually, dedup, in walk order. Kept as the parity
    /// oracle so the optimisation cannot silently change the file universe. Takes explicit
    /// roots (each a dir or a file) so a file-root case can be exercised too.
    #[cfg(test)]
    fn scan_stats_over_roots_reference(roots: &[PathBuf]) -> Vec<FileStat> {
        let mut stats: Vec<FileStat> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for root in roots {
            for entry in WalkDir::new(root).follow_links(true) {
                let entry = match entry {
                    Ok(e) => e,
                    Err(_) => continue,
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                match entry.path().extension().and_then(|e| e.to_str()) {
                    Some("bsl") | Some("xml") => {}
                    _ => continue,
                }
                let path =
                    entry.path().canonicalize().unwrap_or_else(|_| entry.path().to_path_buf());
                if !seen.insert(path.clone()) {
                    continue;
                }
                let (mtime, len) = entry
                    .metadata()
                    .ok()
                    .map(|m| {
                        let mtime = m
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                            .map(|d| d.as_nanos())
                            .unwrap_or(0);
                        (mtime, m.len())
                    })
                    .unwrap_or((0, 0));
                let content_hash =
                    std::fs::read(&path).ok().map(|bytes| *blake3::hash(&bytes).as_bytes());
                let sidecar_stale = project_model::file_role::is_form_sidecar_path(&path)
                    && crate::graph::scan::ordinary_sidecar_is_stale(&path, mtime);
                stats.push(FileStat {
                    path: path.to_string_lossy().into_owned(),
                    canonical: path,
                    walked: entry.path().to_path_buf(),
                    mtime,
                    len,
                    content_hash,
                    stat: crate::graph::content_hash::StatIdentity {
                        len,
                        mtime_ns: mtime,
                        change: None,
                    },
                    observed_at_ns: None,
                    text_revision: None,
                    sidecar_stale,
                });
            }
        }
        stats
    }

    /// The parallel, per-directory-canonical scan yields the same `(canonical path,
    /// fingerprint)` set as the sequential reference — through nested directories, a
    /// symlinked subtree, and a file symlink (all canonicalise to the same targets, so
    /// dedup collapses the duplicate reachable paths identically).
    #[test]
    fn scan_file_stats_matches_reference() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Configuration.xml"), "<Configuration/>").unwrap();
        write_common_module(root, "Сервер", true, "&НаСервере\nФункция Ч() Экспорт КонецФункции");
        write_common_module(
            root,
            "Клиент",
            false,
            "&НаКлиенте\nПроцедура П() Экспорт КонецПроцедуры",
        );
        // A deeper nested directory.
        write(
            root,
            "Documents/Док/Forms/Форма/Ext/Form/Module.bsl",
            "Процедура Р() КонецПроцедуры",
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // A real subtree reachable BOTH directly and through a directory symlink.
            write(root, "_real/Sub/File.bsl", "Процедура С() КонецПроцедуры");
            symlink(root.join("_real"), root.join("Linked")).unwrap();
            // A file that is itself a symlink to a real `.bsl`.
            symlink(root.join("CommonModules/Сервер/Ext/Module.bsl"), root.join("Alias.bsl"))
                .unwrap();
        }

        // A scan-root that is itself a FILE (a misconfigured extension path), which the
        // partitioning must still stat rather than silently drop. It lives OUTSIDE the
        // directory roots so it is reachable ONLY as an explicit file-root.
        let ext_dir = stdx::test_temp::tempdir().unwrap();
        let file_root = ext_dir.path().join("Standalone.xml");
        std::fs::write(&file_root, "<Configuration/>").unwrap();
        let mut roots = scan_roots(root);
        roots.push(file_root.clone());

        let key = |s: &FileStat| (s.path.clone(), s.fingerprint());
        let mut got: Vec<_> = scan_stats_over_roots(&roots).0.iter().map(key).collect();
        let mut want: Vec<_> = scan_stats_over_roots_reference(&roots).iter().map(key).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want, "parallel scan must match the sequential reference byte-for-byte");
        assert!(!got.is_empty(), "the fixture produced files");
        let file_root_canonical =
            file_root.canonicalize().unwrap_or(file_root).to_string_lossy().into_owned();
        assert!(
            got.iter().any(|(p, _)| *p == file_root_canonical),
            "a file scan-root must be stat'd, not dropped",
        );
    }
}

#[cfg(test)]
mod form_twin_tests {
    use super::super::scan::workspace_fingerprint;
    use super::super::state::lock_recover;
    use super::super::test_support::{
        sample_workspace, seed_cache, wait_ready, write, write_extension_workspace,
    };
    use super::super::GraphState;
    use super::PublishAttemptOutcome;
    use super::GRAPH_BUILD_BATCH;
    use crate::graph_db::build_graph_database;
    use rusqlite::Connection;
    use std::path::Path;

    fn wait_for_build_to_settle(graph: &GraphState) {
        let mut deadline = crate::change_hub::test_support::Patience::new(
            crate::change_hub::test_support::STATE_CEILING,
            std::time::Duration::from_millis(10),
        );
        while graph.build_in_flight() {
            assert!(deadline.allows(), "initial graph build did not settle");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    fn build(root: &Path, out: &Path) {
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        build_graph_database(
            &project,
            &universe,
            out,
            GRAPH_BUILD_BATCH,
            &crate::graph_db::GraphMeta {
                revision: 1,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: 0,
                built_at: "t".to_string(),
                publication_id: "test-1".to_owned(),
            },
        )
        .unwrap();
    }

    fn shape(out: &Path) -> (i64, i64, Vec<(String, String)>) {
        let conn = Connection::open(out).unwrap();
        let nodes: i64 = conn.query_row("SELECT COUNT(*) FROM nodes", [], |r| r.get(0)).unwrap();
        let edges: i64 = conn.query_row("SELECT COUNT(*) FROM edges", [], |r| r.get(0)).unwrap();
        let mut stmt = conn
            .prepare("SELECT name, qualified FROM nodes WHERE name = 'ПриОткрытии' ORDER BY id")
            .unwrap();
        let form_nodes = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        (nodes, edges, form_nodes)
    }

    fn full_projection(out: &Path) -> (Vec<String>, Vec<String>) {
        let conn = Connection::open(out).unwrap();
        let collect = |sql: &str, columns: usize| {
            let mut stmt = conn.prepare(sql).unwrap();
            stmt.query_map([], |row| {
                (0..columns)
                    .map(|index| {
                        row.get::<_, rusqlite::types::Value>(index)
                            .map(|value| format!("{value:?}"))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map(|parts| parts.join("|"))
            })
            .unwrap()
            .map(Result::unwrap)
            .collect()
        };
        (
            collect(
                "SELECT id,kind,name,qualified,module,file_root_id,file_path,name_offset,sig_end,src_start,src_end,dispatch,is_export,addressable FROM nodes ORDER BY id",
                14,
            ),
            collect(
                "SELECT from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses FROM edges ORDER BY from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses",
                8,
            ),
        )
    }

    /// Starts a graph over `root` and waits until its first build is served.
    fn started_graph(root: &Path) -> GraphState {
        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);
        graph
    }

    /// Reloads `graph` over the edited tree and compares the rows it then serves with a cold
    /// build. A reload that falls back is right by construction: its caller rebuilds everything.
    /// A refused one is not, the graph keeps serving the rows from before the edit.
    fn assert_reload_matches_cold_build(graph: &GraphState, root: &Path) {
        match graph.try_incremental_reload(root, 2, 0) {
            PublishAttemptOutcome::Published => {}
            PublishAttemptOutcome::FallBack => return,
            PublishAttemptOutcome::Refused(failure) => {
                panic!("the reload was refused: {failure:?}")
            }
        }
        let cold = root.join("cold.db");
        build(root, &cold);
        let served = full_projection(&crate::cache::graph_db_path(root));
        let expected = full_projection(&cold);
        assert_eq!(served.0, expected.0, "nodes match a cold build");
        assert_eq!(served.1, expected.1, "edges match a cold build");
    }

    fn write_catalog_attribute(root: &Path, name: &str, attribute: &str) {
        let id = if name == "Контрагенты" { 2 } else { 1 };
        write(
            root,
            &format!("Catalogs/{name}.xml"),
            &format!(
                r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses"><Catalog uuid="00000000-0000-0000-0000-0000000000{id:02}"><Properties><Name>{name}</Name><CodeLength>9</CodeLength></Properties><ChildObjects><Attribute uuid="00000000-0000-0000-0000-0000000010{id:02}"><Properties><Name>{attribute}</Name><Type><Type>xs:string</Type></Type></Properties></Attribute></ChildObjects></Catalog></MetaDataObject>"#
            ),
        );
    }

    /// Дерево с форменным модулем `Module.BSL` собирается в тот же граф, что его
    /// нижнерегистровый близнец: узлы, рёбра и квалифицированное имя форменного
    /// обработчика совпадают.
    #[test]
    fn a_case_variant_form_module_builds_the_same_graph_shape() {
        let body = "&НаКлиенте\nПроцедура ПриОткрытии() Сервер.Считать();\nКонецПроцедуры";
        let lower = stdx::test_temp::tempdir().unwrap();
        sample_workspace(lower.path());
        write(lower.path(), "Catalogs/C/Forms/F/Ext/Form/Module.bsl", body);
        let lower_out = lower.path().join("out/graph.db");
        build(lower.path(), &lower_out);

        let upper = stdx::test_temp::tempdir().unwrap();
        sample_workspace(upper.path());
        write(upper.path(), "Catalogs/C/Forms/F/Ext/Form/Module.BSL", body);
        let upper_out = upper.path().join("out/graph.db");
        build(upper.path(), &upper_out);

        let (lower_nodes, lower_edges, lower_form) = shape(&lower_out);
        let (upper_nodes, upper_edges, upper_form) = shape(&upper_out);

        // Положительный контроль: форменный обработчик действительно в графе.
        assert!(!lower_form.is_empty(), "обработчик формы обязан быть узлом графа");
        assert_eq!(lower_nodes, upper_nodes, "число узлов");
        assert_eq!(lower_edges, upper_edges, "число рёбер");
        // Квалификация здесь путевая (метаданных в фикстуре нет), а написание
        // самого файла у близнецов и ДОЛЖНО отличаться — сравниваем структуру
        // с точностью до ASCII-регистра пути.
        let fold = |v: Vec<(String, String)>| -> Vec<(String, String)> {
            v.into_iter().map(|(n, q)| (n, q.to_ascii_lowercase())).collect()
        };
        assert_eq!(fold(lower_form), fold(upper_form), "квалификация форменного обработчика");
    }

    #[test]
    fn local_mdo_attribute_and_form_xml_delta_matches_cold_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_catalog_attribute(root, "Товары", "ИНН");
        write_catalog_attribute(root, "Контрагенты", "Код");
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nЗапрос = \"ВЫБРАТЬ КПП ИЗ Справочник.Товары\";\nСправочники.Товары.СоздатьЭлемент();\nВозврат 1;\nКонецФункции",
        );
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10"><ChildItems><InputField name="ПолеКПП" id="1"><DataPath>Объект.КПП</DataPath><Events><Event name="OnChange">ПриИзменении</Event></Events></InputField></ChildItems><Attributes><Attribute name="Объект"><Type><v8:Type>cfg:CatalogObject.Товары</v8:Type></Type><MainAttribute>true</MainAttribute></Attribute></Attributes></Form>"#,
        );
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form/Module.bsl",
            "&НаКлиенте\nПроцедура ПриИзменении(Элемент)\nКонецПроцедуры",
        );
        write(
            root,
            "Catalogs/Контрагенты/Forms/Связь/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" xmlns:v8="http://v8.1c.ru/8.1/data/core" version="2.10"><ChildItems><InputField name="ПолеКПП" id="1"><DataPath>Товар.КПП</DataPath></InputField></ChildItems><Attributes><Attribute name="Товар"><Type><v8:Type>cfg:CatalogObject.Товары</v8:Type></Type></Attribute></Attributes></Form>"#,
        );
        write(
            root,
            "Catalogs/Контрагенты/Forms/Связь/Ext/Form/Module.bsl",
            "&НаКлиенте\nПроцедура ПриОткрытии(Элемент)\nКонецПроцедуры",
        );

        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);

        // First prove the fixture itself represents both owners and their structural
        // form edges before the metadata-only patch is allowed to touch either row.
        let cold = root.join("cold-owner.db");
        build(root, &cold);
        let initial = full_projection(&crate::cache::graph_db_path(root));
        assert_eq!(initial, full_projection(&cold), "initial owner graph equals cold build");
        assert!(initial.0.iter().any(|row| row.contains("mdo/Catalog/Контрагенты")));
        assert!(initial.0.iter().any(|row| row.contains("form/Catalog/Контрагенты/Связь")));
        assert!(initial.1.iter().any(|row| {
            row.contains("mdo/Catalog/Контрагенты")
                && row.contains("form/Catalog/Контрагенты/Связь")
                && row.contains("contains")
        }));

        write_catalog_attribute(root, "Товары", "КПП");
        build(root, &cold);
        let post_edit_cold = full_projection(&cold);
        assert!(post_edit_cold.0.iter().any(|row| row.contains("mdo/Catalog/Контрагенты")));
        assert!(post_edit_cold.0.iter().any(|row| row.contains("form/Catalog/Контрагенты/Связь")));
        assert!(post_edit_cold.1.iter().any(|row| {
            row.contains("mdo/Catalog/Контрагенты")
                && row.contains("form/Catalog/Контрагенты/Связь")
                && row.contains("contains")
        }));
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &cache.exclusions(root));
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let metadata_path: std::path::PathBuf =
            root.canonicalize().unwrap().join("Catalogs/Товары.xml").components().collect();
        let (owners, forms) = crate::graph_db::local_metadata_delta(
            &project,
            &universe,
            &crate::cache::graph_db_path(root),
            std::slice::from_ref(&metadata_path),
        )
        .unwrap()
        .expect("existing catalog attribute edit is a local owner delta");
        let semantic_hash = crate::graph::scan::xml_semantic_hash_file(&metadata_path)
            .map(|hash| u64::from_le_bytes(hash[..8].try_into().expect("blake3 hash >= 8 bytes")));
        // Separate the form modules from the representative to exercise frozen cross-batch reads.
        let patch = crate::graph_db::compute_body_patch_with_metadata(
            &project,
            &universe,
            &crate::cache::graph_db_path(root),
            &[],
            std::slice::from_ref(&metadata_path),
            &owners,
            &forms,
            &[(metadata_path.clone(), semantic_hash)],
            None,
            stdx::batch::BatchBudget::files(1),
        )
        .unwrap();
        assert!(
            patch.reprojected_modules() > 0,
            "an XML-only owner delta also reprojects its unchanged BSL consumers"
        );
        let projected = patch.rows_for_test();
        assert!(projected.nodes.iter().any(|node| node.id == "mdo/Catalog/Контрагенты"));
        assert!(projected.nodes.iter().any(|node| node.id == "form/Catalog/Контрагенты/Связь"));
        assert!(projected.edges.iter().any(|edge| {
            edge.from_id == "mdo/Catalog/Контрагенты"
                && edge.to_id == "form/Catalog/Контрагенты/Связь"
                && edge.kind == "contains"
        }));
        assert!(!graph.build_in_flight(), "metadata patch starts after the initial build settles");
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        assert_eq!(
            full_projection(&cold),
            post_edit_cold,
            "incremental publish leaves cold baseline untouched"
        );

        let compare_projection = |message: &str| {
            let actual = full_projection(&crate::cache::graph_db_path(root));
            let expected = full_projection(&cold);
            let difference = |actual: &[String], expected: &[String]| {
                let mut missing = expected.to_vec();
                let mut extra = Vec::new();
                for row in actual {
                    if let Some(position) = missing.iter().position(|candidate| candidate == row) {
                        missing.remove(position);
                    } else {
                        extra.push(row.clone());
                    }
                }
                (missing, extra)
            };
            let (missing_nodes, extra_nodes) = difference(&actual.0, &expected.0);
            let (missing_edges, extra_edges) = difference(&actual.1, &expected.1);
            assert!(
                missing_nodes.is_empty()
                    && extra_nodes.is_empty()
                    && missing_edges.is_empty()
                    && extra_edges.is_empty(),
                "{message}; missing nodes={missing_nodes:?}; extra nodes={extra_nodes:?}; missing edges={missing_edges:?}; extra edges={extra_edges:?}"
            );
        };
        compare_projection("metadata-only patch preserves incoming query, manager and form edges");
        let query_and_manager: i64 = Connection::open(crate::cache::graph_db_path(root))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM edges WHERE kind IN ('query_ref','manager_creates') AND from_id = 'method/common/Сервер/Считать' AND to_id = 'mdo/Catalog/Товары'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            query_and_manager >= 2,
            "unchanged BSL's incoming owner edges were retained: {query_and_manager}"
        );
        let incoming_edges: i64 = Connection::open(crate::cache::graph_db_path(root))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM edges WHERE (kind = 'query_ref' AND from_id = 'method/common/Сервер/Считать' AND to_id = 'attribute/Catalog/Товары/КПП') OR (kind = 'data_binding' AND to_id = 'attribute/Catalog/Товары/КПП')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            incoming_edges, 3,
            "new query and both owner-local and foreign form consumers resolve the new attribute"
        );

        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform"><ChildItems><InputField name="ПолеКПП" id="1"><DataPath>Объект.КПП</DataPath><Events><Event name="OnChange">ПриИзменении</Event></Events></InputField></ChildItems></Form>"#,
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));

        build(root, &cold);
        compare_projection("local form replacement keeps the neighboring owner and graph edges");
        assert!(full_projection(&cold).0.iter().any(|row| row.contains("mdo/Catalog/Контрагенты")));
        assert!(full_projection(&cold).0.iter().any(|row| row.contains("ПолеКПП")));
    }

    const SERVER_BODY: &str = "CommonModules/Сервер/Ext/Module.bsl";

    /// A subsystem holds the common module's object in the graph whether or not it is called.
    fn write_subsystem_over_the_server_module(root: &Path) {
        write(
            root,
            "Subsystems/Продажи.xml",
            r#"<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:xr="http://v8.1c.ru/8.3/xcf/readable" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><Subsystem uuid="00000000-0000-0000-0000-000000000025"><Properties><Name>Продажи</Name><Content><xr:Item xsi:type="xr:MDObjectRef">CommonModule.Сервер</xr:Item></Content></Properties><ChildObjects/></Subsystem></MetaDataObject>"#,
        );
    }

    /// The file the graph on disk names as the definition of the common module.
    fn server_module_defined_by(root: &Path) -> String {
        Connection::open(crate::cache::graph_db_path(root))
            .unwrap()
            .query_row(
                "SELECT file_path FROM nodes WHERE id = 'mdo/CommonModule/Сервер'",
                [],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A common module is defined by its body when there is one and by its XML otherwise. The
    /// object keeps up with a body that is removed or comes back, and a body an extension adds
    /// does not take the object over from the base configuration.
    #[test]
    fn a_common_module_node_follows_its_body() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write_subsystem_over_the_server_module(root);
        let xml = std::fs::read_to_string(root.join("CommonModules/Сервер.xml")).unwrap();
        write(root, "ext/a/CommonModules/Сервер.xml", &xml);
        let graph = started_graph(root);
        assert_eq!(server_module_defined_by(root), SERVER_BODY);

        let text = std::fs::read_to_string(root.join(SERVER_BODY)).unwrap();
        std::fs::remove_file(root.join(SERVER_BODY)).unwrap();
        assert_reload_matches_cold_build(&graph, root);
        assert_eq!(server_module_defined_by(root), "CommonModules/Сервер.xml");

        write(root, SERVER_BODY, &text);
        assert_reload_matches_cold_build(&graph, root);
        assert_eq!(server_module_defined_by(root), SERVER_BODY);

        std::fs::remove_file(root.join(SERVER_BODY)).unwrap();
        write(
            root,
            "ext/a/CommonModules/Сервер/Ext/Module.bsl",
            "Процедура Дополнить() Экспорт\nКонецПроцедуры",
        );
        assert_reload_matches_cold_build(&graph, root);
        assert_eq!(server_module_defined_by(root), "CommonModules/Сервер.xml");
    }

    /// A version-30 graph could keep a common module on the file that defined it before its
    /// body appeared. The sources match its fingerprint, so only the format sends it to a
    /// rebuild.
    #[test]
    fn a_version_30_graph_with_a_misplaced_common_module_is_rebuilt() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_subsystem_over_the_server_module(root);
        seed_cache(root, workspace_fingerprint(root));
        Connection::open(crate::cache::graph_db_path(root))
            .unwrap()
            .execute_batch(
                "UPDATE nodes SET file_path = 'CommonModules/Сервер.xml'
                 WHERE id = 'mdo/CommonModule/Сервер';
                 UPDATE meta SET value = '30' WHERE key = 'schema_version';",
            )
            .unwrap();
        assert_eq!(server_module_defined_by(root), "CommonModules/Сервер.xml");

        let _graph = started_graph(root);

        assert_eq!(server_module_defined_by(root), SERVER_BODY);
    }

    /// After a common module moves onto its XML descriptor, editing that descriptor takes the
    /// local metadata delta path and must not duplicate incoming structural edges such as
    /// `subsystem_membership`.
    #[test]
    fn editing_common_module_xml_after_body_removal_does_not_duplicate_incoming_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_subsystem_over_the_server_module(root);
        let graph = started_graph(root);

        std::fs::remove_file(root.join(SERVER_BODY)).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        assert_eq!(server_module_defined_by(root), "CommonModules/Сервер.xml");

        let xml_rel = "CommonModules/Сервер.xml";
        let xml = std::fs::read_to_string(root.join(xml_rel)).unwrap();
        write(root, xml_rel, &xml.replace("<Privileged>false", "<Privileged>true"));
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));

        let cold = root.join("cold.db");
        build(root, &cold);
        let served = full_projection(&crate::cache::graph_db_path(root));
        let expected = full_projection(&cold);
        assert_eq!(served.0, expected.0, "nodes match a cold build");
        assert_eq!(served.1, expected.1, "edges match a cold build");

        let db = Connection::open(crate::cache::graph_db_path(root)).unwrap();
        let edge_count: i64 = db
            .query_row(
                "SELECT count(*) FROM edges WHERE kind = 'subsystem_membership' AND to_id = 'mdo/CommonModule/Сервер'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let degree: i64 = db
            .query_row(
                "SELECT degree FROM in_degree WHERE id = 'mdo/CommonModule/Сервер'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(edge_count, 1);
        assert_eq!(degree, 1);
    }

    /// Common-module file keys come from the frozen scan snapshot rather than re-canonicalizing
    /// live disk during SQL write, so a transient symlink swap before commit cannot point the
    /// base node at another module's body.
    #[cfg(unix)]
    #[test]
    fn common_module_file_update_uses_scanned_snapshot_key() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write_subsystem_over_the_server_module(root);
        let xml = std::fs::read_to_string(root.join("CommonModules/Сервер.xml")).unwrap();
        write(root, "ext/a/CommonModules/Сервер.xml", &xml);
        let ext_body_rel = "ext/a/CommonModules/Сервер/Ext/Module.bsl";
        write(root, ext_body_rel, "// old\n");

        let db = crate::cache::graph_db_path(root);
        build(root, &db);
        write(root, ext_body_rel, "// new\n");

        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &cache.exclusions(root));
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let meta = crate::graph_db::GraphMeta {
            revision: 2,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: universe.files.len(),
            built_at: "test".to_owned(),
            publication_id: "patch-2".to_owned(),
        };
        let patch = crate::graph_db::compute_body_patch(
            &project,
            &universe,
            &db,
            &[root.join(ext_body_rel).canonicalize().unwrap()],
            GRAPH_BUILD_BATCH,
        )
        .unwrap();

        let base = root.join(SERVER_BODY);
        let saved = root.join("saved-server-body.bsl");
        std::fs::rename(&base, &saved).unwrap();
        std::os::unix::fs::symlink(root.join("CommonModules/Клиент/Ext/Module.bsl"), &base)
            .unwrap();
        let tx = crate::graph_db::begin_body_patch(
            &db,
            &project,
            &universe,
            &patch,
            &meta,
            false,
            std::time::Duration::MAX,
        )
        .unwrap();
        std::fs::remove_file(&base).unwrap();
        std::fs::rename(saved, base).unwrap();
        tx.commit().unwrap();

        assert_eq!(server_module_defined_by(root), SERVER_BODY);

        // The same snapshot-key guarantee holds when reprojecting the XML descriptor after the
        // body is removed and the descriptor is transiently retargeted during SQL write.
        std::fs::remove_file(root.join(SERVER_BODY)).unwrap();
        let graph = started_graph(root);
        let xml_rel = "CommonModules/Сервер.xml";
        let xml_text = std::fs::read_to_string(root.join(xml_rel)).unwrap();
        write(root, xml_rel, &xml_text.replace("<Privileged>false", "<Privileged>true"));
        drop(graph);

        let project = crate::graph::ProjectSnapshot::load_excluding(root, &cache.exclusions(root));
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let xml_abs = root.join(xml_rel).canonicalize().unwrap();
        let xml_paths = std::slice::from_ref(&xml_abs);
        let (owners, forms) =
            crate::graph_db::local_metadata_delta(&project, &universe, &db, xml_paths)
                .unwrap()
                .unwrap();
        let xml_hash = crate::graph::scan::xml_semantic_hash_file(&xml_abs)
            .map(|h| u64::from_le_bytes(h[..8].try_into().unwrap()));
        let xml_patch = crate::graph_db::compute_body_patch_with_metadata(
            &project,
            &universe,
            &db,
            &[],
            xml_paths,
            &owners,
            &forms,
            &[(xml_abs.clone(), xml_hash)],
            None,
            GRAPH_BUILD_BATCH,
        )
        .unwrap();
        let saved_xml = root.join("saved-server-xml.xml");
        std::fs::rename(&xml_abs, &saved_xml).unwrap();
        std::os::unix::fs::symlink(root.join("CommonModules/Клиент.xml"), &xml_abs).unwrap();
        let xml_meta = crate::graph_db::GraphMeta {
            revision: 3,
            fingerprint: crate::graph_db::GraphFp::default(),
            files: universe.files.len(),
            built_at: "test".to_owned(),
            publication_id: "patch-3".to_owned(),
        };
        let xml_tx = crate::graph_db::begin_body_patch(
            &db,
            &project,
            &universe,
            &xml_patch,
            &xml_meta,
            false,
            std::time::Duration::MAX,
        )
        .unwrap();
        std::fs::remove_file(&xml_abs).unwrap();
        std::fs::rename(saved_xml, &xml_abs).unwrap();
        xml_tx.commit().unwrap();

        assert_eq!(server_module_defined_by(root), xml_rel);
    }

    /// Writes the module and the single input field `item` of the form at `rel`.
    fn write_form_with_item(root: &Path, rel: &str, item: &str) {
        write(root, &format!("{rel}/Ext/Form/Module.bsl"), "Процедура П()\nКонецПроцедуры");
        write(
            root,
            &format!("{rel}/Ext/Form.xml"),
            &format!(
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems><InputField name='{item}' id='1'/></ChildItems></Form>"
            ),
        );
    }

    /// Reloads `graph` over the edited tree, requiring an incremental publish (not a fallback),
    /// and asserts the published graph matches a cold build.
    fn assert_incremental_publish_matches_cold_build(graph: &GraphState, root: &Path) {
        assert!(
            matches!(graph.try_incremental_reload(root, 2, 0), PublishAttemptOutcome::Published),
            "expected incremental reload to publish"
        );
        let cold = root.join("cold.db");
        build(root, &cold);
        let served = full_projection(&crate::cache::graph_db_path(root));
        let expected = full_projection(&cold);
        assert_eq!(served.0, expected.0, "nodes match a cold build");
        assert_eq!(served.1, expected.1, "edges match a cold build");
    }

    #[cfg(windows)]
    #[test]
    fn case_rename_in_junction_extension_reloads_the_stored_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = &base.join("cf");
        let ext = base.join("ext");
        sample_workspace(root);
        write(root, "Configuration.xml", "<Configuration/>");
        write(&ext, "Configuration.xml", "<Configuration/>");
        write(root, "bsl-analyzer.toml", "[source]\nroot = \".\"\nextensions = [{ name = \"Alias\", path = \"Alias\", scope = \"InfoBase\" }]\n");
        write(
            &ext,
            "CommonModules/First/Ext/Module.bsl",
            "Процедура Проба() Экспорт\nКонецПроцедуры",
        );
        let result = std::process::Command::new("cmd.exe")
            .current_dir(dir.path())
            .args(["/d", "/c", "mklink", "/J", r"cf\Alias", "ext"])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        let graph = started_graph(root);
        let db = crate::cache::graph_db_path(root);
        let keys = || {
            let conn = Connection::open(&db).unwrap();
            let mut stmt = conn.prepare("SELECT file_root_id, file_path FROM nodes WHERE kind='method' AND name='Проба'").unwrap();
            stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let before = keys();
        assert_eq!(before.len(), 1);
        assert!(!before[0].0.is_empty(), "{before:?}");
        std::fs::rename(ext.join("CommonModules/First"), ext.join("CommonModules/FIRST")).unwrap();
        assert_incremental_publish_matches_cold_build(&graph, root);
        assert_eq!(
            keys(),
            vec![(before[0].0.clone(), "CommonModules/FIRST/Ext/Module.bsl".to_owned())]
        );
    }

    #[test]
    fn symlink_or_junction_alias_edit_triggers_incremental_safety_check() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(root, "Configuration.xml", "<Configuration/>");
        crate::graph::test_support::write_common_module(
            root,
            "Alpha",
            true,
            "&НаСервере\nПроцедура П() Экспорт\nСправочники.Товары.НайтиПоКоду(\"1\");\nКонецПроцедуры",
        );
        crate::graph::test_support::write_common_module(
            root,
            "Beta",
            true,
            "&НаСервере\nПроцедура П() Экспорт\nСправочники.ТОВАРЫ.НайтиПоКоду(\"1\");\nКонецПроцедуры",
        );
        let target = root.join("Z/CommonModules/Alpha");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::rename(root.join("CommonModules/Alpha"), &target).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, root.join("CommonModules/Alpha")).unwrap();
        #[cfg(windows)]
        {
            let result = std::process::Command::new("cmd.exe")
                .current_dir(root)
                .args([
                    "/d",
                    "/c",
                    "mklink",
                    "/J",
                    r"CommonModules\Alpha",
                    r"Z\CommonModules\Alpha",
                ])
                .output()
                .unwrap();
            assert!(result.status.success(), "{result:?}");
        }

        let graph = started_graph(root);
        let db_path = crate::cache::graph_db_path(root);
        let conn = Connection::open(&db_path).unwrap();
        let before_mdos: Vec<String> = conn
            .prepare("SELECT id FROM nodes WHERE kind = 'mdo' ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        drop(conn);
        assert!(
            before_mdos.iter().any(|id| id == "mdo/Catalog/Товары" || id == "mdo/Catalog/ТОВАРЫ"),
            "control: initial graph must contain the undeclared catalog ref: {before_mdos:?}"
        );
        write(
            root,
            "CommonModules/Alpha/Ext/Module.bsl",
            "&НаСервере\nПроцедура П() Экспорт\nКонецПроцедуры",
        );
        let outcome = graph.try_incremental_reload(root, 2, 0);
        assert!(
            matches!(outcome, PublishAttemptOutcome::FallBack),
            "dropping a shared aux reference from a symlinked/junctioned module must fall back; decisions={:?}",
            lock_recover(&graph.incremental_decisions)
        );
    }

    #[test]
    fn case_rename_of_form_dir_removes_old_form_xml_from_files() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_form_with_item(root, "CommonForms/Форма", "Поле1");

        let graph = started_graph(root);
        std::fs::rename(root.join("CommonForms/Форма/Ext"), root.join("CommonForms/Форма/EXT"))
            .unwrap();
        assert_incremental_publish_matches_cold_build(&graph, root);

        let db = crate::cache::graph_db_path(root);
        let conn = Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT root_id, path FROM files WHERE path LIKE '%Form.xml' ORDER BY path")
            .unwrap();
        let rows: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![(String::new(), "CommonForms/Форма/EXT/Form.xml".to_owned())]);
    }

    /// Replacing a removed module file with a symlink to another live module makes the removed
    /// path the live module's walked alias. Incremental cleanup must still delete only the
    /// removed module's own key and never touch the symlink target's rows.
    #[cfg(unix)]
    #[test]
    fn removed_file_replaced_by_symlink_to_live_module_deletes_only_removed_key() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        crate::graph::test_support::write_common_module(
            root,
            "A",
            true,
            "&НаСервере\nПроцедура ИзМодуляА() Экспорт\nКонецПроцедуры",
        );
        crate::graph::test_support::write_common_module(
            root,
            "Jobs",
            true,
            "&НаСервере\nПроцедура ИзМодуляДжобс() Экспорт\nКонецПроцедуры",
        );

        let graph = started_graph(root);
        let removed_bsl = root.join("CommonModules/A/Ext/Module.bsl");
        let target_bsl = root.join("CommonModules/Jobs/Ext/Module.bsl");
        std::fs::remove_file(&removed_bsl).unwrap();
        std::os::unix::fs::symlink(&target_bsl, &removed_bsl).unwrap();

        let scan = crate::graph::universe::ScannedUniverse::scan(&[root.to_path_buf()]);
        let target_canonical = std::fs::canonicalize(&target_bsl).unwrap();
        let walked_for_target = scan.walked_path_for(&target_canonical);
        assert_eq!(
            walked_for_target,
            Some(
                std::fs::canonicalize(root)
                    .unwrap()
                    .join("CommonModules/A/Ext/Module.bsl")
                    .as_path()
            ),
            "control: removed path must win the walked alias for the live target"
        );

        let outcome = graph.try_incremental_reload(root, 2, 0);
        assert!(
            matches!(outcome, PublishAttemptOutcome::Published),
            "incremental reload should publish when only A was removed; decisions={:?}",
            lock_recover(&graph.incremental_decisions)
        );

        let db = crate::cache::graph_db_path(root);
        let conn = Connection::open(&db).unwrap();
        let bsl_files: Vec<String> = conn
            .prepare(
                "SELECT path FROM files WHERE path LIKE 'CommonModules/%/Module.bsl' ORDER BY path",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            bsl_files,
            vec![
                "CommonModules/Jobs/Ext/Module.bsl".to_owned(),
                "CommonModules/Клиент/Ext/Module.bsl".to_owned(),
                "CommonModules/Сервер/Ext/Module.bsl".to_owned(),
            ]
        );

        let methods: Vec<(String, String)> = conn
            .prepare("SELECT id, file_path FROM nodes WHERE kind = 'method' ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            methods.iter().any(|(id, path)| {
                id == "method/common/Jobs/ИзМодуляДжобс"
                    && path == "CommonModules/Jobs/Ext/Module.bsl"
            }),
            "live symlink target method must survive: {methods:?}"
        );
        assert!(
            !methods.iter().any(|(id, _)| id.contains("ИзМодуляА")),
            "removed module method must be deleted: {methods:?}"
        );
    }

    /// A base form and the extension form of the same name share one node, so a patch that
    /// replaces it for one of them has to keep the elements of the other.
    #[test]
    fn form_module_edit_keeps_the_namesake_forms_elements() {
        let edited = "Процедура П()\nА = 1;\nКонецПроцедуры";
        for (base, extension) in [
            ("CommonForms/Карточка", "CommonForms/Карточка"),
            ("CommonForms/Карточка", "CommonForms/карточка"),
            ("Catalogs/Товары/Forms/Карточка", "Catalogs/Товары/Forms/Карточка"),
        ] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            write_extension_workspace(root, false);
            let extension = format!("ext/a/{extension}");
            write_form_with_item(root, base, "Код");
            write_form_with_item(root, &extension, "Цена");
            write_form_with_item(root, "CommonForms/Список", "Отбор");
            let graph = started_graph(root);

            for form in [extension.as_str(), base] {
                write(root, &format!("{form}/Ext/Form/Module.bsl"), edited);
                assert_incremental_publish_matches_cold_build(&graph, root);
                let items = full_projection(&crate::cache::graph_db_path(root))
                    .0
                    .iter()
                    .filter(|row| row.contains("form_item/"))
                    .count();
                assert_eq!(items, 3, "an edit of {form} keeps the elements of every form");
            }

            let xml_path = root.join(format!("{base}/Ext/Form.xml"));
            let xml_text = std::fs::read_to_string(&xml_path).unwrap();
            std::fs::write(&xml_path, xml_text.replace("Код", "Артикул")).unwrap();
            assert_incremental_publish_matches_cold_build(&graph, root);
            let items = full_projection(&crate::cache::graph_db_path(root))
                .0
                .iter()
                .filter(|row| row.contains("form_item/"))
                .count();
            assert_eq!(items, 3, "an edit of {base}/Ext/Form.xml keeps the elements of every form");

            std::fs::remove_file(root.join(format!("{extension}/Ext/Form/Module.bsl"))).unwrap();
            assert_incremental_publish_matches_cold_build(&graph, root);
            let items = full_projection(&crate::cache::graph_db_path(root))
                .0
                .iter()
                .filter(|row| row.contains("form_item/"))
                .count();
            assert_eq!(items, 2, "removing {extension} leaves only base and unrelated form items");
        }
    }

    /// Adding or removing a symlink alias over an extension form changes its walked form key
    /// without changing its canonical `.bsl` content hash. Editing a `Form.xml` must fall back
    /// to a full rebuild in both directions rather than drop or leak rows under the old key.
    #[cfg(unix)]
    #[test]
    fn form_xml_edit_falls_back_when_namesake_form_symlink_changes() {
        // Case 1: symlink added after the initial build.
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        write_form_with_item(root, "CommonForms/Card", "Code");
        write_form_with_item(root, "ext/a/CommonForms/Card", "Price");
        let graph = started_graph(root);

        std::os::unix::fs::symlink("Card", root.join("ext/a/CommonForms/Alias")).unwrap();
        let xml = root.join("CommonForms/Card/Ext/Form.xml");
        let text = std::fs::read_to_string(&xml).unwrap();
        std::fs::write(&xml, text.replace("Code", "Number")).unwrap();
        assert!(
            matches!(graph.try_incremental_reload(root, 2, 0), PublishAttemptOutcome::FallBack),
            "adding a symlink over a namesake form must trigger a full rebuild on Form.xml edit"
        );

        // Case 2: symlink removed after the initial build (both base namesakes: Card and Alias).
        for base_form in ["CommonForms/Card", "CommonForms/Alias"] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            write_extension_workspace(root, false);
            write_form_with_item(root, base_form, "Code");
            write_form_with_item(root, "ext/a/CommonForms/Card", "Price");
            let link = root.join("ext/a/CommonForms/Alias");
            std::os::unix::fs::symlink("Card", &link).unwrap();
            let graph = started_graph(root);

            std::fs::remove_file(&link).unwrap();
            let xml = root.join(format!("{base_form}/Ext/Form.xml"));
            let text = std::fs::read_to_string(&xml).unwrap();
            std::fs::write(&xml, text.replace("Code", "Number")).unwrap();
            assert!(
                matches!(graph.try_incremental_reload(root, 2, 0), PublishAttemptOutcome::FallBack),
                "removing a form symlink must trigger a full rebuild on {base_form}/Ext/Form.xml edit"
            );
        }
    }

    #[test]
    fn incremental_form_reload_deduplicates_case_variant_extension_form_edges() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        for rel in ["CommonForms/Card/Ext", "ext/a/CommonForms/card/Ext"] {
            write(root, &format!("{rel}/Form/Module.bsl"), "Процедура П()\nКонецПроцедуры");
            write(
                root,
                &format!("{rel}/Form.xml"),
                "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems><InputField name='X' id='1'/></ChildItems></Form>",
            );
        }
        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);

        write(
            root,
            "CommonForms/Card/Ext/Form.xml",
            "<Form xmlns='http://v8.1c.ru/8.3/xcf/logform'><ChildItems><InputField name='Y' id='1'/></ChildItems></Form>",
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));

        let count: i64 = Connection::open(crate::cache::graph_db_path(root))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM edges WHERE from_id = 'form/common/card' AND to_id = 'form_item/common/card/X' AND kind = 'contains'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "case-variant extension form edge must not duplicate on reload");
    }

    /// `Справочники.X.М()` touches the catalog while its manager module does not declare `М`,
    /// and belongs to the method once it does. The caller is not edited in either direction.
    #[test]
    fn a_manager_method_takes_over_the_calls_that_named_it() {
        use super::super::test_support::write_common_module as write_common;

        let manager = "Catalogs/Товары/Ext/ManagerModule.bsl";
        let method = |export: &str| format!("Процедура Подобрать(){export}\nКонецПроцедуры\n");
        let other = "Процедура Иное() Экспорт\nКонецПроцедуры\n";
        for (declared, before) in [
            (method(" Экспорт"), None),
            (method(""), None),
            (method(" Экспорт"), Some(other)),
            (method(""), Some(other)),
        ] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            sample_workspace(root);
            write_catalog_attribute(root, "Товары", "Артикул");
            write_common(
                root,
                "Обмен",
                true,
                "Процедура Тест() Экспорт\n\tСправочники.Товары.подобрать();\n\tА = Справочники.Товары.СоздатьЭлемент();\nКонецПроцедуры\n",
            );
            if let Some(before) = before {
                write(root, manager, before);
            }
            let graph = started_graph(root);
            let assert_patched = || {
                assert!(
                    matches!(
                        graph.try_incremental_reload(root, 2, 0),
                        PublishAttemptOutcome::Published
                    ),
                    "the edit is served by a patch, not by a full build",
                );
                let cold = root.join("cold.db");
                build(root, &cold);
                let served = crate::cache::graph_db_path(root);
                assert_eq!(full_projection(&served), full_projection(&cold));
                assert_eq!(unresolved_calls_dump(&served), unresolved_calls_dump(&cold));
                assert_eq!(dynamic_calls(&served), 0, "a manager call is not a dynamic one");
            };

            write(root, manager, &format!("{}{declared}", before.unwrap_or_default()));
            assert_patched();

            match before {
                Some(before) => write(root, manager, before),
                None => std::fs::remove_file(root.join(manager)).unwrap(),
            }
            assert_patched();
        }
    }

    #[test]
    fn a_manager_method_survives_delete_and_case_rename_with_uniform_unresolved_scope() {
        use super::super::test_support::write_common_module as write_common;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_catalog_attribute(root, "Товары", "Артикул");
        write_common(
            root,
            "Обмен",
            true,
            "Процедура Тест() Экспорт\n\tСправочники.Товары.подобрать();\nКонецПроцедуры\n",
        );
        let original = "Catalogs/Товары/Ext/ManagerModule.bsl";
        let renamed = "Catalogs/ТОВАРЫ/Ext/ManagerModule.bsl";
        write(root, original, "Процедура Иное() Экспорт\nКонецПроцедуры\n");
        let graph = started_graph(root);

        let assert_matches_cold = |revision: u64| {
            assert!(matches!(
                graph.try_incremental_reload(root, revision, 0),
                PublishAttemptOutcome::Published
            ));
            let cold = root.join(format!("cold_{revision}.db"));
            build(root, &cold);
            let served = crate::cache::graph_db_path(root);
            assert_eq!(full_projection(&served), full_projection(&cold));
            assert_eq!(unresolved_calls_dump(&served), unresolved_calls_dump(&cold));
        };

        // Deleting a manager module that did not declare `Подобрать` leaves `unresolved_calls`
        // matching the cold build's canonical folded scope.
        std::fs::remove_file(root.join(original)).unwrap();
        assert_matches_cold(2);

        // Re-adding the manager module under a different directory casing (or same on case-insensitive FS)
        // with `Подобрать() Экспорт` must resolve the caller via the canonical folded scope.
        write(root, renamed, "Процедура Подобрать() Экспорт\nКонецПроцедуры\n");
        assert_matches_cold(3);
    }

    #[test]
    fn a_manager_method_takes_over_callers_without_configuration_xml() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "CommonModules/Обмен/Ext/Module.bsl",
            "Процедура Тест() Экспорт\n\tСправочники.Товары.подобрать();\nКонецПроцедуры\n",
        );
        let graph = started_graph(root);
        write(
            root,
            "Catalogs/Товары/Ext/ManagerModule.bsl",
            "Процедура Подобрать() Экспорт\nКонецПроцедуры\n",
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        let cold = root.join("cold.db");
        build(root, &cold);
        let served = crate::cache::graph_db_path(root);
        assert_eq!(full_projection(&served), full_projection(&cold));
        assert_eq!(unresolved_calls_dump(&served), unresolved_calls_dump(&cold));
    }

    #[test]
    fn a_manager_method_matches_nfd_and_nfc_object_names() {
        use super::super::test_support::write_common_module as write_common;

        let nfd = "\u{1100}\u{1161}";
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write_catalog_attribute(root, nfd, "Артикул");
        write_common(
            root,
            "Обмен",
            true,
            &format!(
                "Процедура Тест() Экспорт\n\tСправочники.{nfd}.подобрать();\nКонецПроцедуры\n"
            ),
        );
        let graph = started_graph(root);
        let manager = format!("Catalogs/{nfd}/Ext/ManagerModule.bsl");
        let served = crate::cache::graph_db_path(root);
        let scopes: Vec<String> = Connection::open(&served)
            .unwrap()
            .prepare("SELECT target_scope FROM unresolved_calls WHERE method_lower = 'подобрать'")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(scopes, vec![ide::folded_scope_for_path(&manager).unwrap()]);

        write(root, &manager, "Процедура Подобрать() Экспорт\nКонецПроцедуры\n");
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        let cold = root.join("cold.db");
        build(root, &cold);
        assert_eq!(full_projection(&served), full_projection(&cold));
        assert_eq!(unresolved_calls_dump(&served), unresolved_calls_dump(&cold));
    }

    fn unresolved_calls_dump(graph: &Path) -> Vec<(String, String, String, String)> {
        Connection::open(graph)
            .unwrap()
            .prepare(
                "SELECT target_scope, method_lower, caller_root_id, caller_path \
                 FROM unresolved_calls \
                 ORDER BY target_scope, method_lower, caller_root_id, caller_path",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn dynamic_calls(graph: &Path) -> i64 {
        Connection::open(graph)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM dynamic_calls", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn incremental_edt_form_reload_updates_file_hash_and_handles_revert() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "Configuration/Configuration.mdo",
            "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Demo</name></m:Configuration>",
        );
        write(
            root,
            "CommonForms/Card/Card.mdo",
            "<m:CommonForm xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000001'><name>Card</name></m:CommonForm>",
        );
        write(root, "CommonForms/Card/Module.bsl", "Процедура П()\nКонецПроцедуры");
        let form_x = "<f:Form xmlns:f='http://g5.1c.ru/v8/dt/form' xmlns:xsi='http://www.w3.org/2001/XMLSchema-instance'><items xsi:type='f:Button'><name>X</name><id>1</id></items></f:Form>";
        let form_y = form_x.replace("<name>X</name>", "<name>Y</name>");
        write(root, "CommonForms/Card/Form.form", form_x);

        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);

        let hash_of = || -> Vec<u8> {
            Connection::open(crate::cache::graph_db_path(root))
                .unwrap()
                .query_row(
                    "SELECT content_hash FROM files WHERE path LIKE '%Form.form'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        let hash_x = hash_of();
        write(root, "CommonForms/Card/Form.form", &form_y);
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        assert_ne!(hash_of(), hash_x, "incremental publish must refresh Form.form content_hash");

        write(root, "CommonForms/Card/Form.form", form_x);
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        let cold = root.join("cold-edt-revert.db");
        build(root, &cold);
        assert_eq!(
            full_projection(&crate::cache::graph_db_path(root)),
            full_projection(&cold),
            "reverted Form.form must match cold graph projection"
        );

        // Multi-root EDT form edge multiplicity stays identical to cold build after incremental reload.
        let ext_dir = stdx::test_temp::tempdir().unwrap();
        let ext_root = ext_dir.path();
        super::super::test_support::write_extension_config(ext_root, false);
        let cfg = "<m:Configuration xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass'><name>Demo</name></m:Configuration>";
        let mdo = "<m:CommonForm xmlns:m='http://g5.1c.ru/v8/dt/metadata/mdclass' uuid='10000000-0000-0000-0000-000000000001'><name>Card</name></m:CommonForm>";
        for prefix in ["", "ext/a/", "ext/b/"] {
            write(ext_root, &format!("{prefix}Configuration/Configuration.mdo"), cfg);
        }
        for prefix in ["", "ext/a/"] {
            write(ext_root, &format!("{prefix}CommonForms/Card/Card.mdo"), mdo);
            write(
                ext_root,
                &format!("{prefix}CommonForms/Card/Module.bsl"),
                "Процедура П()\nКонецПроцедуры",
            );
            write(ext_root, &format!("{prefix}CommonForms/Card/Form.form"), form_x);
        }
        let ext_graph = GraphState::for_workspace_with_cache(
            ext_root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(ext_root),
        );
        ext_graph.ensure_loading();
        wait_ready(&ext_graph);
        wait_for_build_to_settle(&ext_graph);
        let form_xy = form_x.replace(
            "</f:Form>",
            "<items xsi:type='f:Button'><name>Y</name><id>2</id></items></f:Form>",
        );
        write(ext_root, "CommonForms/Card/Form.form", &form_xy);
        assert!(matches!(
            ext_graph.try_incremental_reload(ext_root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        let ext_cold = ext_root.join("cold-edt-ext.db");
        build(ext_root, &ext_cold);
        let degree_of = |db_path: &Path| -> i64 {
            Connection::open(db_path)
                .unwrap()
                .query_row(
                    "SELECT degree FROM in_degree WHERE id = 'form_item/common/Card/X'",
                    [],
                    |row| row.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            degree_of(&crate::cache::graph_db_path(ext_root)),
            degree_of(&ext_cold),
            "incremental EDT form reload must preserve multi-root edge multiplicity"
        );
        assert_eq!(degree_of(&ext_cold), 2);
    }

    #[test]
    fn adding_and_removing_form_module_with_existing_xml_matches_cold_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform"><ChildItems><InputField name="ПолеИНН" id="1"><DataPath>Объект.Код</DataPath></InputField></ChildItems></Form>"#,
        );
        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        let cold = root.join("cold-form-membership.db");
        let compare_cold = || {
            build(root, &cold);
            assert_eq!(
                full_projection(&crate::cache::graph_db_path(root)),
                full_projection(&cold),
                "form owner membership must match a cold graph"
            );
        };

        let module = root.join("Catalogs/Товары/Forms/Карточка/Ext/Form/Module.bsl");
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form/Module.bsl",
            "&НаКлиенте\nПроцедура ПриОткрытии(Элемент)\nКонецПроцедуры",
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        compare_cold();
        assert!(full_projection(&crate::cache::graph_db_path(root))
            .0
            .iter()
            .any(|row| row.contains("form/Catalog/Товары/Карточка")));

        std::fs::remove_file(module).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        compare_cold();
        assert!(!full_projection(&crate::cache::graph_db_path(root))
            .0
            .iter()
            .any(|row| row.contains("form/Catalog/Товары/Карточка")));
    }

    fn apply_one_module_patch(root: &Path, source_db: &Path, changed_path: &Path, serial: u64) {
        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let project = crate::graph::ProjectSnapshot::load_excluding(root, &cache.exclusions(root));
        let universe = crate::graph::universe::ScannedUniverse::scan_project(&project);
        let patched = root.join(format!("patched-{serial}.db"));
        crate::graph_db::update_graph_database_bodies(
            &project,
            &universe,
            source_db,
            &patched,
            &[changed_path.to_path_buf()],
            GRAPH_BUILD_BATCH,
            &crate::graph_db::GraphMeta {
                revision: serial,
                fingerprint: crate::graph_db::GraphFp::default(),
                files: universe.files.len(),
                built_at: "test".to_owned(),
                publication_id: format!("patch-{serial}"),
            },
        )
        .unwrap();
        std::fs::copy(patched, source_db).unwrap();
    }

    fn assert_last_module_roundtrip(root: &Path, module_rel: &str, body: &str) {
        let module = root.join(module_rel);
        let canonical_module = module.canonicalize().unwrap();
        let graph_db = crate::cache::graph_db_path(root);
        build(root, &graph_db);
        let cold = root.join("cold-last-module.db");
        let compare_cold = |step: &str| {
            build(root, &cold);
            assert_eq!(
                full_projection(&graph_db),
                full_projection(&cold),
                "{step}: zero/one module graph must match a cold build"
            );
        };
        compare_cold("initial module");
        let initial = full_projection(&graph_db);
        let mdo = "mdo/Catalog/Товары";
        let attribute = "attribute/Catalog/Товары/ИНН";
        assert!(initial.0.iter().any(|row| row.contains(mdo)), "custom MDO row present");
        assert!(
            initial.0.iter().any(|row| row.contains(attribute)),
            "custom attribute row present"
        );
        assert!(
            initial.1.iter().any(|row| row.contains(mdo)
                && row.contains(attribute)
                && row.contains("contains")),
            "custom catalog containment edge present"
        );

        std::fs::remove_file(&module).unwrap();
        apply_one_module_patch(root, &graph_db, &canonical_module, 2);
        compare_cold("after deleting the only module");
        assert!(
            full_projection(&graph_db).0.is_empty(),
            "zero-module cold projection has no nodes"
        );
        assert!(
            full_projection(&graph_db).1.is_empty(),
            "zero-module cold projection has no edges"
        );

        write(root, module_rel, body);
        let restored_path = module.canonicalize().unwrap();
        apply_one_module_patch(root, &graph_db, &restored_path, 3);
        compare_cold("after restoring the first module");
        let restored = full_projection(&graph_db);
        assert!(restored.0.iter().any(|row| row.contains(attribute)));
        assert!(restored.1.iter().any(|row| row.contains(mdo) && row.contains(attribute)));
    }

    fn assert_public_last_module_roundtrip(root: &Path, module_rel: &str, body: &str) {
        let module = root.join(module_rel);
        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);
        let graph_db = crate::cache::graph_db_path(root);
        let cold = root.join("cold-public-last-module.db");
        let compare_cold = |step: &str| {
            build(root, &cold);
            assert_eq!(
                full_projection(&graph_db),
                full_projection(&cold),
                "{step}: public reload must match a cold build"
            );
        };
        compare_cold("initial module");
        let initial = full_projection(&graph_db);
        let mdo = "mdo/Catalog/Товары";
        let attribute = "attribute/Catalog/Товары/ИНН";
        assert!(initial.0.iter().any(|row| row.contains(attribute)));
        assert!(initial.1.iter().any(|row| {
            row.contains(mdo) && row.contains(attribute) && row.contains("contains")
        }));
        let full_builds = graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst);

        std::fs::remove_file(&module).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        compare_cold("after deleting the only module");
        assert!(full_projection(&graph_db).0.is_empty());
        assert!(full_projection(&graph_db).1.is_empty());
        assert_eq!(
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst),
            full_builds,
            "deleting the sole module used the public incremental path"
        );

        write(root, module_rel, body);
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        compare_cold("after restoring the first module");
        let restored = full_projection(&graph_db);
        assert!(restored.0.iter().any(|row| row.contains(attribute)));
        assert!(restored.1.iter().any(|row| {
            row.contains(mdo) && row.contains(attribute) && row.contains("contains")
        }));
        assert_eq!(
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst),
            full_builds,
            "restoring the first module used the public incremental path"
        );
    }

    fn setup_custom_catalog_workspace(root: &Path) {
        sample_workspace(root);
        std::fs::remove_file(root.join("CommonModules/Клиент/Ext/Module.bsl")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Сервер/Ext/Module.bsl")).unwrap();
        write_catalog_attribute(root, "Товары", "ИНН");
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform"><ChildItems><InputField name="ПолеИНН" id="1"><DataPath>Объект.ИНН</DataPath></InputField></ChildItems></Form>"#,
        );
    }

    #[test]
    fn removing_and_restoring_the_sole_form_module_matches_cold_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        std::fs::remove_file(root.join("CommonModules/Клиент/Ext/Module.bsl")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Сервер/Ext/Module.bsl")).unwrap();
        write_catalog_attribute(root, "Товары", "ИНН");
        write(
            root,
            "Catalogs/Товары/Forms/Карточка/Ext/Form.xml",
            r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform"><ChildItems><InputField name="ПолеИНН" id="1"><DataPath>Объект.ИНН</DataPath></InputField></ChildItems></Form>"#,
        );
        let module_rel = "Catalogs/Товары/Forms/Карточка/Ext/Form/Module.bsl";
        let body = "&НаКлиенте\nПроцедура ПриОткрытии(Элемент)\nКонецПроцедуры";
        write(root, module_rel, body);
        assert_last_module_roundtrip(root, module_rel, body);
    }

    #[test]
    fn removing_and_restoring_the_sole_ordinary_module_matches_cold_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        std::fs::remove_file(root.join("CommonModules/Клиент/Ext/Module.bsl")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Сервер/Ext/Module.bsl")).unwrap();
        write_catalog_attribute(root, "Товары", "ИНН");
        let module_rel = "CommonModules/Единственный/Ext/Module.bsl";
        let body = "&НаСервере\nФункция M() Экспорт\nВозврат 1;\nКонецФункции";
        crate::graph::test_support::write_common_module(root, "Единственный", true, body);
        assert_last_module_roundtrip(root, module_rel, body);
    }

    #[test]
    fn public_reload_roundtrips_the_sole_form_module_with_custom_catalog_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        setup_custom_catalog_workspace(root);
        let module_rel = "Catalogs/Товары/Forms/Карточка/Ext/Form/Module.bsl";
        let body = "&НаКлиенте\nПроцедура ПриОткрытии(Элемент)\nКонецПроцедуры";
        write(root, module_rel, body);
        assert_public_last_module_roundtrip(root, module_rel, body);
    }

    #[test]
    fn public_reload_roundtrips_the_sole_ordinary_module_with_custom_catalog_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        setup_custom_catalog_workspace(root);
        let module_rel = "CommonModules/Единственный/Ext/Module.bsl";
        let body = "&НаСервере\nФункция M() Экспорт\nВозврат 1;\nКонецФункции";
        crate::graph::test_support::write_common_module(root, "Единственный", true, body);
        assert_public_last_module_roundtrip(root, module_rel, body);
    }

    #[test]
    fn public_reload_accepts_empty_fingerprints_for_current_schema_zero_module_graph() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        std::fs::remove_file(root.join("CommonModules/Клиент/Ext/Module.bsl")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Клиент.xml")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Сервер/Ext/Module.bsl")).unwrap();
        std::fs::remove_file(root.join("CommonModules/Сервер.xml")).unwrap();
        let module_rel = "CommonModules/Единственный/Ext/Module.bsl";
        let body = "Процедура M()\nКонецПроцедуры";
        write(root, module_rel, body);
        let module = root.join(module_rel);
        let graph = GraphState::for_workspace_with_cache(
            root.to_path_buf(),
            crate::cache::WorkspaceCacheLayout::for_workspace(root),
        );
        graph.ensure_loading();
        wait_ready(&graph);
        wait_for_build_to_settle(&graph);
        let graph_db = crate::cache::graph_db_path(root);
        let full_builds = graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst);

        std::fs::remove_file(&module).unwrap();
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        assert_eq!(full_projection(&graph_db), (Vec::new(), Vec::new()));
        let stored_empty =
            crate::graph_db::stored_fingerprints_in(&Connection::open(&graph_db).unwrap());
        assert!(stored_empty.is_empty(), "plain-BSL zero graph has no fingerprint rows");

        write(root, module_rel, body);
        assert!(matches!(
            graph.try_incremental_reload(root, 3, 0),
            PublishAttemptOutcome::Published
        ));
        let cold = root.join("cold-no-xml-first-module.db");
        build(root, &cold);
        assert_eq!(full_projection(&graph_db), full_projection(&cold));
        assert_eq!(
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst),
            full_builds,
            "current-schema empty publications remain eligible for incremental reload"
        );
    }

    #[test]
    fn adding_and_removing_a_bsl_module_matches_a_cold_projection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        crate::graph::test_support::write_common_module(
            root,
            "Дополнительный",
            true,
            "&НаСервере\nФункция Extra() Экспорт\nВозврат 1;\nКонецФункции",
        );
        write(
            root,
            "CommonModules/Сервер/Ext/Module.bsl",
            "&НаСервере\nФункция Считать() Экспорт\nВозврат Дополнительный.Extra();\nКонецФункции",
        );
        let extra: std::path::PathBuf = root
            .canonicalize()
            .unwrap()
            .join("CommonModules/Дополнительный/Ext/Module.bsl")
            .components()
            .collect();
        std::fs::remove_file(&extra).unwrap();

        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache);
        graph.ensure_loading();
        wait_ready(&graph);

        let initial = Connection::open(crate::cache::graph_db_path(root)).unwrap();
        let unresolved_rows: Vec<(String, String, String)> = initial
            .prepare("SELECT target_scope, method_lower, caller_path FROM unresolved_calls ORDER BY target_scope, method_lower")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert!(
            unresolved_rows.iter().any(|(_, method, path)| method == "extra"
                && path.replace('\\', "/").ends_with("CommonModules/Сервер/Ext/Module.bsl")),
            "cold graph must record the unresolved caller reverse index: {unresolved_rows:?}"
        );

        let cold = root.join("cold.db");
        let projection = |path: &Path| {
            let conn = Connection::open(path).unwrap();
            let read = |sql: &str, count: usize| {
                let mut stmt = conn.prepare(sql).unwrap();
                stmt.query_map([], |row| {
                    (0..count)
                        .map(|i| row.get::<_, rusqlite::types::Value>(i).map(|v| format!("{v:?}")))
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map(|parts| parts.join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
            };
            (
                read(
                    "SELECT id,kind,name,qualified,module,file_root_id,file_path,name_offset,sig_end,src_start,src_end,dispatch,is_export,addressable FROM nodes ORDER BY id",
                    14,
                ),
                read(
                    "SELECT from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses FROM edges ORDER BY from_id,to_id,kind,provenance,call_start,call_end,call_absent,crosses",
                    8,
                ),
            )
        };
        let compare_cold = || {
            build(root, &cold);
            assert_eq!(projection(&crate::cache::graph_db_path(root)), projection(&cold));
        };

        std::fs::create_dir_all(extra.parent().unwrap()).unwrap();
        std::fs::write(&extra, "&НаСервере\nФункция Extra() Экспорт\nВозврат 1;\nКонецФункции")
            .unwrap();
        let project = crate::graph::ProjectSnapshot::load(root);
        let universe = crate::graph::universe::ScannedUniverse::scan(&project.scan_roots);
        let current_modules = universe
            .files
            .iter()
            .filter(|(_, path)| {
                bsl_conventions::str_has_extension(
                    path.to_string_lossy().as_ref(),
                    bsl_conventions::BSL_EXTENSION,
                )
            })
            .count();
        let profile = crate::graph_db::recompute_module_profiles(
            &project,
            &universe.files,
            std::slice::from_ref(&extra),
        )
        .unwrap();
        let profile = profile.get(&extra.to_string_lossy().to_string()).unwrap();
        let roots = project.search_roots.as_ref().unwrap();
        let planned = crate::graph_db::caller_delta_plan(
            &crate::cache::graph_db_path(root),
            &[(&extra.to_string_lossy(), profile)],
            Some(roots),
        )
        .unwrap();
        assert!(
            planned.as_ref().is_some_and(|callers| callers
                .iter()
                .any(|path| path.ends_with("CommonModules/Сервер/Ext/Module.bsl"))),
            "caller delta must select the unresolved caller; sig={}, exports={:?}, refs={unresolved_rows:?}, plan={planned:?}",
            profile.sig_hash,
            profile.exported_lower
        );
        assert_eq!(planned.as_ref().unwrap().len(), 1, "fixture has one dependent caller");
        let affected_modules = 1 + planned.as_ref().unwrap().len();
        assert_eq!(
            current_modules, 3,
            "fixture currently has the new module and two existing modules"
        );
        assert_eq!(affected_modules, 2, "the delta is the new module plus its proven caller");
        assert!(
            affected_modules * 2 > current_modules,
            "affected/current modules = {affected_modules}/{current_modules}; safe caller closure exceeds half"
        );
        assert!(matches!(
            graph.try_incremental_reload(root, 2, 0),
            PublishAttemptOutcome::Published
        ));
        compare_cold();

        std::fs::remove_file(&extra).unwrap();
        let removed = graph.try_incremental_reload(root, 3, 0);
        let (was_published, outcome) = match removed {
            PublishAttemptOutcome::Published => (true, "published".to_owned()),
            PublishAttemptOutcome::FallBack => (false, "full-build fallback".to_owned()),
            PublishAttemptOutcome::Refused(failure) => (false, failure.message),
        };
        assert!(
            was_published,
            "delete should publish incrementally ({outcome}); status={:?}; decisions={:?}",
            graph.status(),
            lock_recover(&graph.incremental_decisions)
        );
        compare_cold();
    }

    #[test]
    fn metadata_version_bump_and_touch_publish_without_bsl_reprojection() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        write_extension_workspace(root, false);
        let config_xml_v1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties>
            <Name>Тестовая</Name>
            <Version>1.0.0.1</Version>
            <Comment>Базовая версия</Comment>
        </Properties>
    </Configuration>
</MetaDataObject>"#;
        write(root, "ext/a/Configuration.xml", config_xml_v1);
        let module_xml = root.join("CommonModules/Сервер.xml");
        let module_v1 = std::fs::read_to_string(&module_xml).unwrap().replace(
            "<Name>Сервер</Name>",
            "<Name>Сервер</Name><Comment>Исходный комментарий</Comment>",
        );
        std::fs::write(&module_xml, module_v1).unwrap();

        let cache = crate::cache::WorkspaceCacheLayout::for_workspace(root);
        let graph = GraphState::for_workspace_with_cache(root.to_path_buf(), cache);
        graph.ensure_loading();
        wait_ready(&graph);

        // Edit extension Configuration.xml and a module comment only: BSL bytes stay unchanged.
        let config_xml_v2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<MetaDataObject xmlns="http://v8.1c.ru/8.3/MDClasses" xmlns:v8="http://v8.1c.ru/8.1/data/core">
    <Configuration uuid="00000000-0000-0000-0000-000000000001">
        <Properties>
            <Name>Тестовая</Name>
            <Version>1.0.0.2</Version>
            <Comment>Обновленная версия</Comment>
        </Properties>
    </Configuration>
</MetaDataObject>"#;
        write(root, "ext/a/Configuration.xml", config_xml_v2);
        let module_v2 = std::fs::read_to_string(&module_xml)
            .unwrap()
            .replace("Исходный комментарий", "Обновленный комментарий");
        std::fs::write(&module_xml, module_v2).unwrap();
        let full_builds_before =
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst);

        let outcome = graph.try_incremental_reload(root, 2, 0);
        assert!(
            matches!(outcome, PublishAttemptOutcome::Published),
            "version bump and comment edit must not fall back to full rebuild; decisions: {:?}",
            lock_recover(&graph.incremental_decisions)
        );

        // Rewriting identical metadata bytes models a touch-only event: the scan diff is empty.
        write(root, "ext/a/Configuration.xml", config_xml_v2);
        let outcome = graph.try_incremental_reload(root, 3, 0);
        assert!(
            matches!(outcome, PublishAttemptOutcome::Published),
            "an empty content diff must acknowledge the event without a full rebuild; decisions: {:?}",
            lock_recover(&graph.incremental_decisions)
        );
        assert_eq!(
            lock_recover(&graph.incremental_decisions).as_slice(),
            ["published", "published"],
            "both no-op publications must avoid the full-build fallback"
        );
        assert_eq!(
            graph.full_builds_started.load(std::sync::atomic::Ordering::SeqCst),
            full_builds_before,
            "extension version/comment changes publish without a full graph build"
        );
    }
}

#[cfg(test)]
mod cache_refusal_tests {
    use super::super::scan::workspace_fingerprint;
    use super::super::test_support::{meta_string, sample_workspace, seed_cache};
    use super::super::{GraphState, GraphStatus};
    use super::PublishAttemptOutcome;
    use std::fs;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    /// Run `f` and keep every warning and error it logged on this thread, each as its message
    /// followed by ` field=value` for every other field.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, Vec<String>) {
        use tracing_subscriber::prelude::*;

        struct Capture(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Line(String, String);
                impl tracing::field::Visit for Line {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        if field.name() == "message" {
                            self.0 = format!("{value:?}");
                        } else {
                            self.1.push_str(&format!(" {}={value:?}", field.name()));
                        }
                    }
                }
                if *event.metadata().level() > tracing::Level::WARN {
                    return;
                }
                let mut line = Line(String::new(), String::new());
                event.record(&mut line);
                self.0.lock().unwrap().push(format!("{}{}", line.0, line.1));
            }
        }

        let lines = Arc::new(Mutex::new(Vec::new()));
        let result = test_utils::with_subscriber(
            tracing_subscriber::registry().with(Capture(lines.clone())),
            f,
        );
        // tracing-core briefly upgrades every registered dispatcher while another test thread
        // registers a callsite, so the subscriber may still be shared here; take the lines.
        let lines = std::mem::take(&mut *lines.lock().unwrap());
        (result, lines)
    }

    /// The one refusal event the cached-graph check logged.
    fn refusal(lines: &[String]) -> &str {
        let refusals: Vec<&String> =
            lines.iter().filter(|line| line.starts_with("cached graph database")).collect();
        assert_eq!(refusals.len(), 1, "expected one cached-graph refusal in {lines:#?}");
        refusals[0]
    }

    fn graph_path(root: &Path) -> std::path::PathBuf {
        crate::cache::WorkspaceCacheLayout::for_workspace(root).graph_db_path()
    }

    /// A workspace with a complete cached build (revision 7) the loader would serve as is.
    fn seeded(root: &Path) -> std::path::PathBuf {
        sample_workspace(root);
        seed_cache(root, workspace_fingerprint(root));
        graph_path(root)
    }

    fn edit_meta(db: &Path, sql: &str) {
        rusqlite::Connection::open(db).unwrap().execute_batch(sql).unwrap();
    }

    /// The loader's own start over `root`: the cached graph's verdict and whether it was served.
    fn load(root: &Path) -> (GraphState, Vec<String>) {
        let graph = GraphState::for_workspace(root.to_path_buf());
        let ((), lines) = logged(|| {
            graph.run_load(false);
        });
        (graph, lines)
    }

    fn served_generation(graph: &GraphState) -> Option<u64> {
        graph.snapshot().map(|snapshot| snapshot.generation)
    }

    /// Asked directly, not through the loader: a refused cache would still be served by the
    /// loader as a stale one while it catches up, which looks the same from outside.
    #[test]
    fn a_complete_current_cache_is_published_as_current_without_a_refusal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let db = seeded(root);

        let graph = GraphState::for_workspace(root.to_path_buf());
        let (outcome, lines) = logged(|| graph.try_publish_cached(root, 0));

        assert!(matches!(outcome, PublishAttemptOutcome::Published), "the cache was not reused");
        assert_eq!(served_generation(&graph), Some(7), "the cached build was not served");
        assert_eq!(meta_string(&db, "built_at"), "cached-build-sentinel");
        assert!(
            !lines.iter().any(|line| line.starts_with("cached graph database")),
            "a usable cache was refused: {lines:#?}"
        );
    }

    #[test]
    fn a_missing_graph_file_is_named_missing_with_its_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let db = graph_path(root);
        assert!(!db.exists());

        let (graph, lines) = load(root);

        let refusal = refusal(&lines);
        assert!(refusal.contains("cannot be reused"), "{refusal}");
        assert!(
            refusal.contains(&format!("graph database file {} does not exist", db.display())),
            "{refusal}"
        );
        assert!(
            !refusal.contains("corrupted") && !refusal.contains("incompatible"),
            "the refusal still lists possible causes: {refusal}"
        );
        assert!(matches!(graph.status(), GraphStatus::Ready { .. }), "no fallback build");
        assert_eq!(served_generation(&graph), Some(1), "the fallback did not build the graph");
    }

    /// A path the program cannot even look at is not reported as absent: only a definite answer
    /// that the file is not there names it missing.
    #[cfg(unix)]
    #[test]
    fn an_unreachable_graph_file_is_not_named_missing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let db = graph_path(root);
        // The cache directory is a plain file: the database path below it cannot be looked up.
        let blocker = db.parent().unwrap();
        fs::create_dir_all(blocker.parent().unwrap()).unwrap();
        fs::write(blocker, b"not a directory").unwrap();
        assert!(db.try_exists().is_err(), "the stand left the path answerable");

        let graph = GraphState::for_workspace(root.to_path_buf());
        let (outcome, lines) = logged(|| graph.try_publish_cached(root, 0));

        assert!(matches!(outcome, PublishAttemptOutcome::FallBack));
        let refusal = refusal(&lines);
        assert!(refusal.contains("opening graph database at"), "{refusal}");
        assert!(!refusal.contains("does not exist"), "called missing: {refusal}");
    }

    #[test]
    fn a_file_that_is_not_sqlite_reports_the_sqlite_cause_and_falls_back() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let db = graph_path(root);
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, vec![0x5a_u8; 8192]).unwrap();

        let (graph, lines) = load(root);

        let refusal = refusal(&lines);
        assert!(refusal.contains("reading meta key schema_version"), "{refusal}");
        assert!(refusal.contains("file is not a database"), "no SQLite cause: {refusal}");
        assert!(!refusal.contains("expected"), "blamed the format version: {refusal}");
        assert!(!refusal.contains("does not exist"), "{refusal}");
        assert_eq!(served_generation(&graph), Some(1), "the fallback did not build the graph");
    }

    #[test]
    fn a_b0_schema_cache_is_rebuilt_before_serving() {
        const B0_SCHEMA_VERSION: u32 = 25;

        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let db = seeded(root);
        let expected = crate::graph_db::SCHEMA_VERSION;
        assert!(expected > B0_SCHEMA_VERSION);
        edit_meta(
            &db,
            &format!("UPDATE meta SET value = '{B0_SCHEMA_VERSION}' WHERE key = 'schema_version'"),
        );

        let (graph, lines) = load(root);

        let refusal = refusal(&lines);
        assert!(
            refusal.contains(&format!("schema_version {B0_SCHEMA_VERSION} != expected {expected}")),
            "{refusal}"
        );
        assert_eq!(served_generation(&graph), Some(1), "the B0 cache was not rebuilt");
        assert_eq!(meta_string(&db, "schema_version"), expected.to_string());
    }

    #[test]
    fn a_newer_schema_names_found_and_expected_and_is_not_overwritten() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let db = seeded(root);
        let expected = crate::graph_db::SCHEMA_VERSION;
        let found = expected + 1;
        edit_meta(&db, &format!("UPDATE meta SET value = '{found}' WHERE key = 'schema_version'"));

        let (graph, lines) = load(root);

        let refusal = refusal(&lines);
        assert!(
            refusal.contains(&format!(
                "schema_version {found} is newer than this program's {expected}"
            )),
            "{refusal}"
        );
        assert!(!refusal.contains("rebuilding"), "a newer format is not rebuilt: {refusal}");
        assert!(matches!(graph.status(), GraphStatus::Failed(_)), "{:?}", graph.status());
        assert_eq!(served_generation(&graph), None);
        assert_eq!(meta_string(&db, "schema_version"), found.to_string(), "overwritten");
        assert_eq!(meta_string(&db, "built_at"), "cached-build-sentinel", "overwritten");
    }

    #[test]
    fn each_missing_publication_marker_is_named() {
        for (key, named) in [
            ("schema_version", "has no schema_version (incomplete build)"),
            ("publication_id", "has no publication_id (incomplete publication)"),
            ("nodes", "is missing node/edge counts (incomplete build)"),
            ("edges", "is missing node/edge counts (incomplete build)"),
        ] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            let db = seeded(root);
            edit_meta(&db, &format!("DELETE FROM meta WHERE key = '{key}'"));

            let (graph, lines) = load(root);

            let refusal = refusal(&lines);
            assert!(refusal.contains(named), "{key}: {refusal}");
            assert_eq!(served_generation(&graph), Some(1), "{key}: served the incomplete cache");
        }
    }

    #[test]
    fn a_force_stale_cache_is_named_incomplete_and_not_served() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        let db = seeded(root);
        edit_meta(&db, "INSERT OR REPLACE INTO meta (key, value) VALUES ('force_stale', '1')");

        let (graph, lines) = load(root);

        let refusal = refusal(&lines);
        assert!(refusal.contains("marked incomplete or changed during publication"), "{refusal}");
        assert_eq!(served_generation(&graph), Some(1), "served the straddled cache");
    }

    /// A journal that cannot be finished stops the loader before any cached-graph check: the
    /// refusal keeps SQLite's own cause, and nothing is published or declared usable.
    #[test]
    fn a_journal_that_cannot_be_recovered_keeps_its_sqlite_cause() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let root = dir.path();
        sample_workspace(root);
        let db = graph_path(root);
        fs::create_dir_all(db.parent().unwrap()).unwrap();
        fs::write(&db, vec![0x5a_u8; 8192]).unwrap();
        let mut journal = db.clone().into_os_string();
        journal.push("-journal");
        fs::write(&journal, vec![0x5a_u8; 4096]).unwrap();

        let (graph, lines) = load(root);

        let failure = lines
            .iter()
            .find(|line| {
                line.starts_with("the graph file's interrupted journal could not be recovered")
            })
            .unwrap_or_else(|| panic!("no recovery failure in {lines:#?}"));
        assert!(failure.contains("file is not a database"), "no SQLite cause: {failure}");
        assert!(failure.contains("to recover its journal"), "no operation: {failure}");
        assert!(
            !lines.iter().any(|line| line.starts_with("cached graph database")),
            "the cached-graph check ran after a failed recovery: {lines:#?}"
        );
        match graph.status() {
            GraphStatus::Failed(message) => {
                assert!(
                    message.contains("interrupted journal could not be recovered"),
                    "{message}"
                );
                assert!(message.contains("file is not a database"), "{message}");
            }
            other => panic!("the loader did not fail: {other:?}"),
        }
        assert!(graph.owes_failed(), "the failure is not owed as an operation error");
        assert_eq!(served_generation(&graph), None, "a graph was published");
        assert_eq!(fs::read(&db).unwrap(), vec![0x5a_u8; 8192], "the graph file was replaced");
    }
}
