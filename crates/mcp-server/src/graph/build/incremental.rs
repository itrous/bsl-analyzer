//! Incremental reload planning and orchestration.

use std::path::{Path, PathBuf};

use crate::graph::scan::relative_event_path;
use crate::graph::state::{lock_recover, GraphState, Published, ReloadState};
use crate::graph::types::GraphStatus;

use super::candidate::publish_force_stale;
use super::patch::{apply_patch_candidate, write_patch_in_place, PatchApplication, PatchPlan};
use super::publish::{open_installed_replacement, publication_base, INSTALL_READERS_WAIT};
use super::{
    install_failure, lost_workspace_failure, BuildCoherence, LoadFailure, LoadFailureReason,
    PublishAttemptOutcome, GRAPH_BUILD_BATCH,
};

impl GraphState {
    pub(super) fn try_incremental_reload(
        &self,
        workspace_root: &Path,
        generation: u64,
        observed_through: u64,
    ) -> PublishAttemptOutcome {
        let mut attempt = crate::patch_metrics::Attempt::start(generation);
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
        let wait = crate::graph::BACKGROUND_READ_WAIT;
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
        let config = crate::patch_metrics::time("configuration");
        let project =
            crate::graph::ProjectSnapshot::load_excluding(workspace_root, &self.cache_exclusions());
        drop(config);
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
        let scan = crate::patch_metrics::time("pre_scan");
        let pre = crate::graph::universe::ScannedUniverse::scan_project(&project);
        drop(scan);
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
        let classify = crate::patch_metrics::time("classify");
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
        let Some(diff) = crate::graph::scan::classify_changes_with_roots(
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
                let current_sig = crate::graph::scan::xml_semantic_hash_file(&path).map(|h| {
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
                let hash = crate::graph::scan::xml_semantic_hash_file(&path).map(|h| {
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
        drop(classify);
        let profiles_timer = crate::patch_metrics::time("profiles");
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
        drop(profiles_timer);
        let planning = crate::patch_metrics::time("plan");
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
                crate::graph::types::SUPERSEDED_GRAPH_ERROR,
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
        drop(planning);
        let built_at = chrono::Utc::now().to_rfc3339();
        #[cfg(test)]
        if let Some(hook) = lock_recover(&self.after_profile_hook).take() {
            hook(self);
        }
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let compute = crate::patch_metrics::time("compute");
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
                Some(&self.declarations),
            ) {
                Ok(patch) => patch,
                Err(err) => match crate::graph_db::incremental_fallback_reason(&err) {
                    Some(reason) => return Ok(std::ops::ControlFlow::Break(reason)),
                    None => return Err(LoadFailure::operation(err)),
                },
            };
            drop(compute);
            let post_scan = crate::patch_metrics::time("post_scan");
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
            drop(post_scan);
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
            crate::patch_metrics::publication(&meta.publication_id);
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
                crate::graph::snapshot::Pausing::Paused(pause) => pause,
                crate::graph::snapshot::Pausing::ReadersBusy => {
                    return Err(LoadFailure::new(
                        LoadFailureReason::TransientRefusal,
                        "a graph read outlasted the installation wait; the patch is prepared \
                         again on the next reload",
                    ));
                }
                crate::graph::snapshot::Pausing::Retired => {
                    return Err(lost_workspace_failure(self))
                }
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
                let install = crate::patch_metrics::time("install");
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
                drop(install);
                attempt.published(publication_id.as_deref());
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
}
