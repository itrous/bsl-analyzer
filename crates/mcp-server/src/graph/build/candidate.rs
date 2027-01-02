//! Full graph candidate build, ownership markers, and pending catch-up resume.

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::graph::state::{lock_recover, GraphState};
use crate::graph_query::GraphDb;

use super::catchup::{catch_up_straddled_candidate, INCREMENTAL_CANDIDATE_BUDGET};
use super::publish::{
    open_installed_replacement, publication_base, publish_or_discard, Replaced,
    INSTALL_RETRY_DELAYS, INSTALL_RETRY_LAST,
};
use super::{
    lost_workspace_failure, BuildCoherence, LoadFailure, LoadFailureReason, PublishedBuild,
    GRAPH_BUILD_BATCH,
};

/// Build the graph into the canonical path with the full publication bracket:
/// fingerprint the workspace before and after (so a build that straddled a disk write
/// is marked `force_stale`), stamp that marker plus the file count into the file's own
/// meta, then atomically rename the temp file into place — a reader sees the previous
/// database until the swap, never a half-written one. Shared by the lazy loader
/// ([`GraphState::run_load`]) and the fused cold build; when `chunk_sink` is present,
/// the search index's chunks are streamed from the same parse pass. Returns
/// a [`PublishedBuild`].
pub(super) fn build_and_publish_graph_file(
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

pub(super) fn build_and_publish_scanned_inner(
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
        physical_topology: crate::graph::scan::topology_u64(&project.configs),
        search_roots: project.search_roots.clone(),
        prepared,
        recovery,
    })
}

/// Take the replacement for this build, waiting while another builder holds it. The access lock
/// does not cover it: a superseded owner lets the graph go once its reads return, while its
/// build may still be writing the replacement by path.
pub(super) fn hold_candidate(
    graph: &GraphState,
    lock_path: &Path,
) -> Result<crate::workspace_lease::ExclusiveFileLock, LoadFailure> {
    hold_candidate_until(graph, lock_path, None)
}

pub(super) fn hold_candidate_until(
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
pub(super) fn left_before_installation(graph: &GraphState, stopping: &str) -> LoadFailure {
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

/// Who a replacement next to the graph belongs to and what it was prepared from, written before
/// the replacement itself: a candidate without one is not this program's to overwrite.
#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct CandidateMarker {
    pub(super) format: u32,
    pub(super) base: Option<String>,
    /// Set once the replacement is stamped, checked and synced; its rows alone look finished
    /// long before that.
    #[serde(default)]
    pub(super) complete: bool,
}

/// Replaced by a rename, never rewritten in place: a marker torn by a crash would read as one of
/// unknown origin and block every later build.
pub(super) fn write_candidate_marker(
    candidate: &Path,
    marker: &CandidateMarker,
) -> Result<(), LoadFailure> {
    let path = candidate_marker_path(candidate);
    let staged = path.with_extension("owner.tmp");
    std::fs::write(&staged, serde_json::to_string(marker).map_err(LoadFailure::operation)?)
        .map_err(LoadFailure::operation)?;
    std::fs::rename(&staged, &path).map_err(LoadFailure::operation)
}

pub(super) fn candidate_marker_path(candidate: &Path) -> PathBuf {
    candidate.with_extension("db.owner")
}

pub(super) fn remove_candidate_files(candidate: &Path) {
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
pub(super) enum CandidateState {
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

pub(super) fn inspect_candidate(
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
    let newer = crate::graph::snapshot::on_disk_identity(candidate)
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
    let mut pending = crate::graph::state::PendingCandidate {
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

/// Whether a finished build must be marked `force_stale` — never served as a
/// coherent snapshot. Two ways to lose the claim: the tree moved while the build
/// ran (the fingerprints differ), or either bracketing scan could not speak for
/// the whole tree (short coverage or degraded identity). The second term is what
/// a fingerprint comparison alone cannot see: an unreadable EMPTY subtree leaves
/// both fingerprints equal while hiding an unknown amount of tree.
pub(super) fn publish_force_stale(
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
pub(super) fn build_candidate_observed_straddle(
    fp_pre: crate::graph_db::GraphFp,
    fp_post: crate::graph_db::GraphFp,
    hub_moved: bool,
) -> bool {
    fp_pre != fp_post || hub_moved
}

/// Continue a full candidate that yielded its bounded catch-up. The candidate and retained hub
/// cursor are one process-local pending item; on restart the incomplete marker is discarded by
/// the existing candidate ownership rules.
pub(super) fn resume_pending_full_candidate(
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
