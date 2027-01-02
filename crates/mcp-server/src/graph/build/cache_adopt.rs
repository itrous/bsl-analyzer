//! Adopting cached local snapshots and centralized PostgreSQL graph baselines.

use std::path::Path;

use crate::graph::snapshot::{PreparedSnapshotPool, SnapshotPrepareError};
use crate::graph::state::{lock_recover, GraphState, Published, ReloadState};
use crate::graph::types::GraphStatus;

use super::{
    install_failure, prepare_failure, LoadFailure, LoadFailureReason, PublishAttemptOutcome,
    GRAPH_BUILD_BATCH,
};

impl GraphState {
    pub(super) fn try_publish_postgres_baseline(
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
            crate::graph::scan::topology_u64(&project.configs),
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

    /// Publish an existing on-disk build instead of rebuilding, when it is still a
    /// valid, current, non-straddled match for the workspace.
    pub(in crate::graph) fn try_publish_cached(
        &self,
        workspace_root: &Path,
        observed_through: u64,
    ) -> PublishAttemptOutcome {
        if self.is_superseded() {
            return PublishAttemptOutcome::Refused(LoadFailure::new(
                LoadFailureReason::Superseded,
                crate::graph::types::SUPERSEDED_GRAPH_ERROR,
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
                crate::graph::content_hash::seed(observations);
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
    pub(in crate::graph) fn try_publish_stale_and_catch_up(
        &self,
        workspace_root: &Path,
    ) -> PublishAttemptOutcome {
        if self.is_superseded() {
            return PublishAttemptOutcome::Refused(LoadFailure::new(
                LoadFailureReason::Superseded,
                crate::graph::types::SUPERSEDED_GRAPH_ERROR,
            ));
        }
        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        // One look at the file answers the token, the topology and the size together.
        let Ok(inspected) = self.inspect_unpublished(|graph| {
            graph.freshness_token().map(|token| {
                (
                    token,
                    crate::graph::scan::graph_matches_live_project(graph, &project),
                    crate::graph::scan::graph_matches_platform_help(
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
            crate::graph::state::lock_recover(&self.debt).record_hook(
                crate::graph::debt::HookDebt { topology: true, roots: false, marks: false },
            );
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
}

/// Whether an on-disk build may be adopted as FRESH. `force_stale` means it never
/// was a coherent snapshot; a fingerprint mismatch means the workspace moved since
/// it was built; an unclean scan means `fp_now` describes only the part of the
/// tree the scan could see — equality against it proves nothing, so adoption is
/// refused even when the values match.
pub(super) fn cache_is_reusable(
    force_stale: bool,
    stored: crate::graph_db::GraphFp,
    fp_now: crate::graph_db::GraphFp,
    scan_clean: bool,
) -> bool {
    !force_stale && scan_clean && stored == fp_now
}
