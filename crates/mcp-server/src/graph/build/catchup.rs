//! Bounded incremental catch-up for straddled graph candidates.

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::Ordering;

#[cfg(test)]
use crate::graph::state::lock_recover;
use crate::graph::state::GraphState;
use crate::graph_query::GraphDb;

use super::{lost_workspace_failure, LoadFailure, GRAPH_BUILD_BATCH};

pub(super) const INCREMENTAL_CANDIDATE_BUDGET: std::time::Duration =
    std::time::Duration::from_secs(60);

pub(super) fn record_retry_busy(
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
pub(super) fn catch_up_straddled_candidate(
    workspace_root: &Path,
    graph: &GraphState,
    candidate: &Path,
    initial_project: &crate::graph::ProjectSnapshot,
    generation: u64,
    base: Option<&str>,
    pending: &mut crate::graph::state::PendingCandidate,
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
        let Some(diff) = crate::graph::scan::classify_changes_with_roots(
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
                let current_sig = crate::graph::scan::xml_semantic_hash_file(&path).map(|hash| {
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
            Some(&graph.declarations),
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
