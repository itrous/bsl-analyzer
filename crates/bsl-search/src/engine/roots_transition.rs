use super::*;

/// Cheap state captured under the live engine lock before a root-transition plan scans disk.
pub struct WorkspaceRootsTransitionSeed {
    epoch: u64,
    overlay_epoch: u64,
    old_roots: WorkspaceRoots,
    next_roots: WorkspaceRoots,
    serves_external_baseline: bool,
    manifest: HashMap<FileKey, String>,
    graph_context_provider: Option<Arc<dyn crate::ports::GraphContextProvider>>,
    embedder: Option<Embedder>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct WorkspaceTransitionFileIdentity {
    abs_path: PathBuf,
    canonical: PathBuf,
    len: u64,
    modified: Option<std::time::SystemTime>,
    read: WorkspaceTransitionReadState,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum WorkspaceTransitionReadState {
    Readable(Vec<u8>),
    InvalidUtf8(Vec<u8>),
    ReadFailed,
}

pub(super) struct PlannedWorkspaceFile {
    key: FileKey,
    identity: WorkspaceTransitionFileIdentity,
    content_hash: Vec<u8>,
    chunks: Vec<crate::Chunk>,
    graph_contexts: Vec<Option<String>>,
    documents: Vec<crate::IndexedDocument>,
    embedding_inputs: Vec<String>,
    source_spans: Vec<Option<crate::SourceSpan>>,
    manifest_fingerprint: String,
}

pub(super) struct PlannedUnreadWorkspaceFile {
    key: FileKey,
    identity: WorkspaceTransitionFileIdentity,
}

/// Off-lock result of scanning and preparing the complete next root universe.
pub struct WorkspaceRootsTransitionPlan {
    epoch: u64,
    overlay_epoch: u64,
    old_roots: WorkspaceRoots,
    next_roots: WorkspaceRoots,
    serves_external_baseline: bool,
    manifest: HashMap<FileKey, String>,
    files: Vec<PlannedWorkspaceFile>,
    unread_files: Vec<PlannedUnreadWorkspaceFile>,
}

/// A prepared transition whose filesystem snapshot was checked immediately before apply.
///
/// Construction is intentionally available only through
/// [`WorkspaceRootsTransitionPlan::revalidate`]. This separates the expensive second walk and
/// content reads from [`SearchEngine::apply_validated_workspace_roots_transition`], whose caller
/// may hold the live engine mutex.
pub struct ValidatedWorkspaceRootsTransitionPlan {
    plan: WorkspaceRootsTransitionPlan,
    staging: Option<WorkspaceRootsTransitionStaging>,
}

pub(super) struct WorkspaceRootsTransitionStaging {
    changed_root_ids: HashSet<String>,
    cleanup: HashSet<FileKey>,
    obsolete_baseline: HashSet<FileKey>,
    /// Every spelling the planned walk reached its files through, ready to be recorded beside
    /// the transition's rows: a root move re-attributes spellings, and the journal has to
    /// follow the world the transition published (github#192).
    spellings: Vec<(String, FileKey)>,
    upserts: Vec<WorkspaceTransitionFile>,
    /// The arguments of the in-place overlay transition, not a rebuilt overlay. Staging must not
    /// hold the engine lock while it scans, and a cache cloned before that scan is a photograph
    /// of a state the commit no longer finds: installing it would erase every mark, entry and
    /// hiding the window admitted. Carrying the arguments instead lets the commit apply the
    /// transition to whatever the live cache has become, so concurrent work is merged rather
    /// than overwritten — and no comparison has to enumerate what "concurrent work" can be.
    unread_present: HashSet<FileKey>,
    overlay_files: Vec<crate::workspace_overlay::WorkspaceTransitionOverlayFile>,
    next_index: VectorIndex,
    embedding_generation: i64,
    removed: usize,
    rebuilt: usize,
    added: usize,
    pending_collection_embeddings: bool,
    pending_overlay_embeddings: bool,
}

/// Observable result of applying a prepared root transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRootsTransitionOutcome {
    Unchanged,
    Applied {
        removed: usize,
        rebuilt: usize,
        added: usize,
        pending_collection_embeddings: bool,
        pending_overlay_embeddings: bool,
    },
    /// The live roots or filesystem moved past the plan. Nothing was changed.
    Superseded,
}

impl WorkspaceRootsTransitionSeed {
    /// Render newly built documents with the graph artifact paired with the root snapshot.
    /// The live engine may still carry the previous publication's provider while this plan is
    /// prepared off-lock, so the orchestrator supplies the just-published provider explicitly.
    pub fn with_graph_context_provider(
        mut self,
        provider: Arc<dyn crate::ports::GraphContextProvider>,
    ) -> Self {
        self.graph_context_provider = Some(provider);
        self
    }

    /// Scan and prepare all lexical documents without borrowing the live engine.
    pub fn plan(self) -> Result<WorkspaceRootsTransitionPlan, SearchError> {
        let declared: Vec<PathBuf> =
            self.next_roots.entries().map(|(_, path)| path.to_path_buf()).collect();
        let set = project_model::SourceSet::scan_in_scope(
            &declared,
            self.next_roots.excluded(),
            self.next_roots.user_excluded(),
        );
        if !set.clean() {
            return Err(SearchError::Index(format!(
                "workspace root transition scan is incomplete: unreadable={}, canonical_fallbacks={}",
                set.unreadable, set.canonical_fallbacks
            )));
        }

        let mut seen = HashSet::new();
        let mut files = Vec::new();
        let mut unread_files = Vec::new();
        for file in &set.files {
            if file.role != project_model::FileRole::Source {
                continue;
            }
            let Some(key) = self.next_roots.root_of(&file.walked, &file.canonical) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            let bytes = stdx::read_gate::read(&file.walked);
            let read = match &bytes {
                Ok(bytes) if std::str::from_utf8(bytes).is_ok() => {
                    WorkspaceTransitionReadState::Readable(blake3::hash(bytes).as_bytes().to_vec())
                }
                Ok(bytes) => WorkspaceTransitionReadState::InvalidUtf8(
                    blake3::hash(bytes).as_bytes().to_vec(),
                ),
                Err(_) => WorkspaceTransitionReadState::ReadFailed,
            };
            let identity = WorkspaceTransitionFileIdentity {
                abs_path: file.walked.clone(),
                canonical: file.canonical.clone(),
                len: file.metadata.len(),
                modified: file.metadata.modified().ok(),
                read,
            };
            let Ok(bytes) = bytes else {
                unread_files.push(PlannedUnreadWorkspaceFile { key, identity });
                continue;
            };
            let Ok(content) = std::str::from_utf8(&bytes) else {
                unread_files.push(PlannedUnreadWorkspaceFile { key, identity });
                continue;
            };
            let (documents, context_failed) = crate::document::prepare_indexed_documents(
                &key,
                content,
                self.graph_context_provider.as_deref(),
                self.embedder.as_ref(),
            )?;
            // A transition applied without some contexts would publish files that no mark
            // owes a render; the plan fails instead and its owner retries the transition.
            if context_failed {
                return Err(SearchError::Index(format!(
                    "graph context unavailable for {}; root transition deferred",
                    key.path
                )));
            }
            let (chunks, graph_contexts, source_spans) =
                crate::document::chunks_contexts_and_spans(&documents);
            let embedding_inputs =
                documents.iter().map(crate::document::semantic_text_for_indexed_document).collect();
            files.push(PlannedWorkspaceFile {
                key: key.clone(),
                identity,
                content_hash: blake3::hash(content.as_bytes()).as_bytes().to_vec(),
                chunks,
                graph_contexts,
                documents,
                embedding_inputs,
                source_spans,
                manifest_fingerprint: crate::workspace_overlay::fingerprint_content(
                    content, &key.path,
                ),
            });
        }

        Ok(WorkspaceRootsTransitionPlan {
            epoch: self.epoch,
            overlay_epoch: self.overlay_epoch,
            old_roots: self.old_roots,
            next_roots: self.next_roots,
            serves_external_baseline: self.serves_external_baseline,
            manifest: self.manifest,
            files,
            unread_files,
        })
    }
}

impl WorkspaceRootsTransitionPlan {
    /// Re-scan and re-read the planned universe without borrowing a live engine.
    ///
    /// `Ok(None)` means create/modify/delete/retarget or a read-state change moved the filesystem
    /// past the plan. An incomplete scan is an error so orchestration keeps the last-known-good
    /// roots and its retry obligation. A clean scan may still contain individually unread files;
    /// their identity and read state are compared without pretending their content was rebuilt.
    pub fn revalidate(self) -> Result<Option<ValidatedWorkspaceRootsTransitionPlan>, SearchError> {
        let declared: Vec<PathBuf> =
            self.next_roots.entries().map(|(_, path)| path.to_path_buf()).collect();
        let set = project_model::SourceSet::scan_in_scope(
            &declared,
            self.next_roots.excluded(),
            self.next_roots.user_excluded(),
        );
        if !set.clean() {
            return Err(SearchError::Index(format!(
                "workspace root transition validation scan is incomplete: unreadable={}, canonical_fallbacks={}",
                set.unreadable, set.canonical_fallbacks
            )));
        }
        let mut validation = HashMap::new();
        for file in &set.files {
            if file.role != project_model::FileRole::Source {
                continue;
            }
            let Some(key) = self.next_roots.root_of(&file.walked, &file.canonical) else {
                continue;
            };
            validation.entry(key).or_insert_with(|| {
                let read = match stdx::read_gate::read(&file.walked) {
                    Ok(bytes) if std::str::from_utf8(&bytes).is_ok() => {
                        WorkspaceTransitionReadState::Readable(
                            blake3::hash(&bytes).as_bytes().to_vec(),
                        )
                    }
                    Ok(bytes) => WorkspaceTransitionReadState::InvalidUtf8(
                        blake3::hash(&bytes).as_bytes().to_vec(),
                    ),
                    Err(_) => WorkspaceTransitionReadState::ReadFailed,
                };
                WorkspaceTransitionFileIdentity {
                    abs_path: file.walked.clone(),
                    canonical: file.canonical.clone(),
                    len: file.metadata.len(),
                    modified: file.metadata.modified().ok(),
                    read,
                }
            });
        }
        if validation.len() != self.files.len() + self.unread_files.len() {
            return Ok(None);
        }
        let matches = self
            .files
            .iter()
            .map(|file| (&file.key, &file.identity))
            .chain(self.unread_files.iter().map(|file| (&file.key, &file.identity)))
            .all(|(key, identity)| validation.get(key) == Some(identity));
        Ok(matches.then_some(ValidatedWorkspaceRootsTransitionPlan { plan: self, staging: None }))
    }
}

impl SearchEngine {
    /// The CONFIGURATION root: the directory every stored path with the reserved
    /// configuration id is spelled against, and the base a caller resolves a hit's relative path
    /// with. Deliberately not the workspace directory of the root table — a configuration
    /// commonly sits in a subdirectory of the project, and the table's workspace exists to make
    /// root identifiers relative, not to resolve paths.
    pub fn configuration_root(&self) -> Option<&std::path::Path> {
        self.workspace_roots.as_ref().and_then(WorkspaceRoots::configuration)
    }

    /// The engine's root table, for a caller that must scan or resolve keys off
    /// the engine lock (the standalone overlay prime).
    pub fn workspace_roots(&self) -> Option<&WorkspaceRoots> {
        self.workspace_roots.as_ref()
    }

    pub fn workspace_roots_epoch(&self) -> u64 {
        self.workspace_roots_epoch
    }

    /// Point the engine at a workspace whose only source root is the workspace
    /// directory itself. Every file found under it is the configuration's, which
    /// is what a caller with no project model to consult can honestly say.
    pub fn set_workspace_root(&mut self, workspace_root: impl Into<std::path::PathBuf>) {
        let workspace_root = workspace_root.into();
        let (roots, _) = WorkspaceRoots::build(&workspace_root, &workspace_root, &[]);
        self.set_workspace_roots(roots);
    }

    /// Install the complete root table during boot. Live callers must use the transition API;
    /// silently assigning another table would leave every root-keyed carrier behind.
    pub fn initialize_workspace_roots(&mut self, roots: WorkspaceRoots) -> Result<(), SearchError> {
        if self.workspace_roots.is_some() {
            return Err(SearchError::Index(
                "workspace roots are already initialized; use a live transition".to_owned(),
            ));
        }
        self.workspace_roots = Some(roots);
        self.workspace_roots_epoch = 1;
        Ok(())
    }

    /// Compatibility entry point for boot and test callers being migrated to the explicit
    /// two-phase API. A live replacement is best-effort: any incomplete scan, superseded plan or
    /// apply failure leaves the old observable state serving and is logged rather than panicking
    /// the daemon. Production live orchestration uses [`Self::workspace_roots_transition_seed`]
    /// directly so it can retain and retry the obligation and act on embedding signals.
    pub fn set_workspace_roots(&mut self, roots: WorkspaceRoots) {
        if self.workspace_roots.is_none() {
            if let Err(error) = self.initialize_workspace_roots(roots) {
                warn!("failed to initialize compatibility workspace roots: {error}");
            }
            return;
        }
        let plan = match self
            .workspace_roots_transition_seed(roots)
            .and_then(WorkspaceRootsTransitionSeed::plan)
        {
            Ok(plan) => plan,
            Err(error) => {
                warn!("compatibility workspace root transition was not planned: {error}");
                return;
            }
        };
        let validated = match plan.revalidate() {
            Ok(Some(validated)) => validated,
            Ok(None) => {
                warn!("compatibility workspace root transition was superseded; old roots retained");
                return;
            }
            Err(error) => {
                warn!("compatibility workspace root transition validation failed: {error}");
                return;
            }
        };
        match self.apply_validated_workspace_roots_transition(validated) {
            Ok(WorkspaceRootsTransitionOutcome::Applied {
                pending_collection_embeddings,
                pending_overlay_embeddings,
                ..
            }) => {
                if pending_collection_embeddings || pending_overlay_embeddings {
                    warn!(
                        pending_collection_embeddings,
                        pending_overlay_embeddings,
                        "compatibility workspace root transition requires an embedding pass; \
                         live orchestration must consume the explicit transition outcome"
                    );
                }
            }
            Ok(WorkspaceRootsTransitionOutcome::Unchanged) => {}
            Ok(WorkspaceRootsTransitionOutcome::Superseded) => {
                warn!("compatibility workspace root transition was superseded; old roots retained");
            }
            Err(error) => {
                warn!(
                    "compatibility workspace root transition failed; old roots retained: {error}"
                );
            }
        }
    }

    /// Capture the cheap inputs of a two-phase live root transition.
    pub fn workspace_roots_transition_seed(
        &self,
        next_roots: WorkspaceRoots,
    ) -> Result<WorkspaceRootsTransitionSeed, SearchError> {
        let old_roots = self.workspace_roots.clone().ok_or_else(|| {
            SearchError::Index("workspace roots must be initialized before transition".to_owned())
        })?;
        let manifest = if self.serves_external_baseline {
            self.dispatched_manifest_fingerprints()?.unwrap_or_default()
        } else {
            HashMap::new()
        };
        let overlay_epoch = self
            .workspace_overlay_cache
            .lock()
            .map_err(|error| {
                SearchError::Index(format!("workspace overlay cache lock error: {error}"))
            })?
            .transition_epoch();
        Ok(WorkspaceRootsTransitionSeed {
            epoch: self.workspace_roots_epoch,
            overlay_epoch,
            old_roots,
            next_roots,
            serves_external_baseline: self.serves_external_baseline,
            manifest,
            graph_context_provider: self.graph_context_provider.clone(),
            embedder: self.embedder.clone(),
        })
    }

    /// Prepare the cache and HNSW candidates without an ownership fence. `None` means a live
    /// input moved past the validated filesystem snapshot; no candidate is published.
    pub fn stage_validated_workspace_roots_transition(
        &self,
        mut validated: ValidatedWorkspaceRootsTransitionPlan,
    ) -> Result<Option<ValidatedWorkspaceRootsTransitionPlan>, SearchError> {
        let plan = &validated.plan;
        if self.workspace_roots_epoch != plan.epoch
            || self.workspace_roots.as_ref() != Some(&plan.old_roots)
            || self.serves_external_baseline != plan.serves_external_baseline
        {
            return Ok(None);
        }
        if plan.old_roots == plan.next_roots {
            return Ok(Some(validated));
        }
        if plan.serves_external_baseline {
            let live_manifest = self.dispatched_manifest_fingerprints()?.unwrap_or_default();
            if live_manifest != plan.manifest {
                return Ok(None);
            }
        }
        let carriers = self.carrier_keys()?;
        let cache = self.workspace_overlay_cache.lock().map_err(|error| {
            SearchError::Index(format!("workspace overlay cache lock error: {error}"))
        })?;
        if cache.transition_epoch() != plan.overlay_epoch {
            return Ok(None);
        }
        let mut known = carriers.all_keys();
        known.extend(cache.root_keyed_keys());
        drop(cache);

        // A root id is the durable identity. Its declared/canonical directory may move while
        // the `(root_id,path)` key space and its content remain unchanged; that move must not
        // evict chunks or vectors. Only ids entering or leaving the table change a key space.
        let old_ids: HashSet<String> = plan.old_roots.ids().map(str::to_owned).collect();
        let next_ids: HashSet<String> = plan.next_roots.ids().map(str::to_owned).collect();
        let changed_ids: HashSet<String> =
            old_ids.symmetric_difference(&next_ids).cloned().collect();
        // A rebound id keeps rows only for keys whose new bytes were compared with the stored
        // ones. An unread key has no bytes to compare, and under an external baseline the stored
        // hash is the baseline's while a local edit lives in the overlay, so neither may inherit
        // what the old directory put there.
        let rebound_ids = plan.old_roots.rebound_root_ids(&plan.next_roots);
        let readable_keys: HashSet<FileKey> =
            plan.files.iter().map(|file| file.key.clone()).collect();
        let unread_keys: HashSet<FileKey> =
            plan.unread_files.iter().map(|file| file.key.clone()).collect();
        let present_keys: HashSet<FileKey> = readable_keys.union(&unread_keys).cloned().collect();

        let mut cleanup: HashSet<FileKey> = known
            .iter()
            .filter(|key| changed_ids.contains(&key.root_id) || !present_keys.contains(*key))
            .cloned()
            .chain(unread_keys.iter().filter(|key| rebound_ids.contains(&key.root_id)).cloned())
            .collect();
        let mut affected_files = Vec::new();
        let mut rebuilt = 0;
        let mut added = 0;
        for file in &plan.files {
            let stored_hash = self.store.file_hash(&file.key.root_id, &file.key.path)?;
            let content_same =
                stored_hash.as_deref().is_some_and(|hash| hash == file.content_hash.as_slice())
                    && !(plan.serves_external_baseline && rebound_ids.contains(&file.key.root_id));
            if changed_ids.contains(&file.key.root_id)
                || !known.contains(&file.key)
                || !content_same
            {
                cleanup.insert(file.key.clone());
                affected_files.push(file);
                if plan.old_roots.contains_id(&file.key.root_id) && known.contains(&file.key) {
                    rebuilt += 1;
                } else {
                    added += 1;
                }
            }
        }

        let obsolete: HashSet<FileKey> =
            cleanup.iter().filter(|key| !present_keys.contains(*key)).cloned().collect();
        let obsolete_baseline: HashSet<FileKey> =
            obsolete.iter().filter(|key| plan.manifest.contains_key(*key)).cloned().collect();

        let upserts: Vec<WorkspaceTransitionFile> = if plan.serves_external_baseline {
            Vec::new()
        } else {
            affected_files
                .iter()
                .map(|file| WorkspaceTransitionFile {
                    key: file.key.clone(),
                    hash: file.content_hash.clone(),
                    chunks: file.chunks.clone(),
                    graph_contexts: file.graph_contexts.clone(),
                    source_spans: file.source_spans.clone(),
                })
                .collect()
        };
        let overlay_files: Vec<WorkspaceTransitionOverlayFile> = if plan.serves_external_baseline {
            affected_files
                .iter()
                .map(|file| {
                    let baseline = plan.manifest.get(&file.key);
                    WorkspaceTransitionOverlayFile {
                        key: file.key.clone(),
                        len: file.identity.len,
                        modified: file.identity.modified,
                        canonical: file.identity.canonical.clone(),
                        file_hash: normalized_file_hash_for_indexed_documents(&file.documents),
                        lexical_documents: file.documents.clone(),
                        embedding_inputs: file.embedding_inputs.clone(),
                        has_baseline: baseline.is_some(),
                        baseline_equal: baseline
                            .is_some_and(|fingerprint| fingerprint == &file.manifest_fingerprint),
                    }
                })
                .collect()
        } else {
            Vec::new()
        };

        let pending_collection_embeddings = !plan.serves_external_baseline
            && self.embedder.is_some()
            && upserts.iter().any(|file| !file.chunks.is_empty());
        let pending_overlay_embeddings = plan.serves_external_baseline
            && (!unread_keys.is_empty() || (self.embedder.is_some() && !affected_files.is_empty()));

        let mut removed_chunk_ids = HashSet::new();
        for key in &cleanup {
            removed_chunk_ids.extend(self.store.chunk_ids_for_file(
                "code",
                &key.root_id,
                &key.path,
            )?);
        }
        let (embedding_generation, mut embeddings) = match self.embedder.as_ref() {
            Some(embedder) => Self::load_embeddings_for_profile(&self.store, embedder, self.dim)?,
            None => self.store.load_all_embeddings_with_generation(self.dim)?,
        };
        embeddings.retain(|(id, _)| !removed_chunk_ids.contains(id));
        #[cfg(test)]
        if crate::store::FORCE_WORKSPACE_TRANSITION_VECTOR_ERROR.with(std::cell::Cell::get) {
            return Err(SearchError::Index(
                "forced workspace transition vector preparation failure".to_owned(),
            ));
        }
        let next_index = VectorIndex::build(self.dim, &embeddings)?;
        // Both spellings of every planned file, collected here where the walk's identities are
        // still in hand — the apply step writes them beside the rows (github#192).
        let spellings = {
            let mut records: Vec<(String, FileKey)> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for (key, identity) in plan
                .files
                .iter()
                .map(|file| (&file.key, &file.identity))
                .chain(plan.unread_files.iter().map(|file| (&file.key, &file.identity)))
            {
                for spelling in [&identity.abs_path, &identity.canonical] {
                    let rendered = spelling.to_string_lossy().into_owned();
                    if !rendered.is_empty() && seen.insert(rendered.clone()) {
                        records.push((rendered, key.clone()));
                    }
                }
            }
            records
        };
        validated.staging = Some(WorkspaceRootsTransitionStaging {
            changed_root_ids: changed_ids,
            cleanup,
            obsolete_baseline,
            spellings,
            upserts,
            unread_present: unread_keys,
            overlay_files,
            next_index,
            embedding_generation,
            removed: obsolete.len(),
            rebuilt,
            added,
            pending_collection_embeddings,
            pending_overlay_embeddings,
        });
        Ok(Some(validated))
    }

    /// Commit one staged root transition under the ownership fence. The only fallible persistent
    /// mutation is one cooperatively-cancellable SQLite transaction; cache, vector and root-table
    /// publication happen together after commit while the already-acquired cache guard is held.
    pub fn apply_staged_workspace_roots_transition(
        &mut self,
        validated: &mut ValidatedWorkspaceRootsTransitionPlan,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<WorkspaceRootsTransitionOutcome, SearchError>> {
        let plan = &validated.plan;
        if self.workspace_roots_epoch != plan.epoch
            || self.workspace_roots.as_ref() != Some(&plan.old_roots)
            || self.serves_external_baseline != plan.serves_external_baseline
        {
            return ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Superseded));
        }
        if plan.old_roots == plan.next_roots {
            return ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Unchanged));
        }
        if plan.serves_external_baseline {
            match self.dispatched_manifest_fingerprints() {
                Ok(Some(manifest)) if manifest == plan.manifest => {}
                Ok(_) => {
                    return ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Superseded));
                }
                Err(error) => return ControlFlow::Continue(Err(error)),
            }
        }
        let Some(staging) = validated.staging.as_ref() else {
            return ControlFlow::Continue(Err(SearchError::Index(
                "workspace root transition was not staged".to_owned(),
            )));
        };
        match self.store.embedding_generation() {
            Ok(generation) if generation == staging.embedding_generation => {}
            Ok(_) => {
                return ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Superseded));
            }
            Err(error) => return ControlFlow::Continue(Err(error)),
        }
        let mut cache = match self.workspace_overlay_cache.lock() {
            Ok(cache) if cache.transition_epoch() == plan.overlay_epoch => cache,
            Ok(_) => {
                return ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Superseded));
            }
            Err(error) => {
                return ControlFlow::Continue(Err(SearchError::Index(format!(
                    "workspace overlay cache lock error: {error}"
                ))));
            }
        };
        match self.store.apply_workspace_roots_transition(
            WorkspaceStoreTransition {
                changed_root_ids: &staging.changed_root_ids,
                cleanup: &staging.cleanup,
                upserts: &staging.upserts,
                token_layout_claim: self.embedder.as_ref().and_then(Embedder::token_layout_claim),
            },
            checkpoint,
        ) {
            Ok(ControlFlow::Break(())) => return ControlFlow::Break(()),
            Err(error) => return ControlFlow::Continue(Err(error)),
            Ok(ControlFlow::Continue(())) => {}
        }
        let staging =
            validated.staging.take().expect("staging checked immediately before the transaction");
        // The transition published a world with these spellings; the journal follows it. Best
        // effort like every journal write: a failure costs the fallback behaviour for those
        // spellings, not the transition that already committed (github#192).
        if let Err(error) = self.store.record_path_spellings("code", &staging.spellings) {
            tracing::warn!("failed to record the transition's path spellings: {error}");
        }
        // Applied to the LIVE cache, never installed over it: whatever the window between
        // staging and this commit admitted — a point mark, a settled refresh, a whole overlay
        // publication — is still there and keeps its meaning. The transition changes only the
        // keys its own root change is about.
        cache.transition_roots(
            &staging.changed_root_ids,
            &staging.cleanup,
            &staging.obsolete_baseline,
            &staging.unread_present,
            staging.overlay_files,
        );
        let prior_coverage = self.semantic_qualification.get().coverage_complete;
        self.invalidate_semantic_coverage();
        if !staging.pending_collection_embeddings && prior_coverage {
            let mut evidence = self.semantic_qualification.get();
            evidence.coverage_complete = true;
            evidence.pending_work = false;
            self.semantic_qualification.set(evidence);
        }
        self.index = staging.next_index;
        self.observe_live_index("live_index_replaced", Reason::RootTransition, Outcome::Completed);
        self.workspace_roots = Some(plan.next_roots.clone());
        self.workspace_roots_epoch += 1;
        ControlFlow::Continue(Ok(WorkspaceRootsTransitionOutcome::Applied {
            removed: staging.removed,
            rebuilt: staging.rebuilt,
            added: staging.added,
            pending_collection_embeddings: staging.pending_collection_embeddings,
            pending_overlay_embeddings: staging.pending_overlay_embeddings,
        }))
    }

    /// Compatibility wrapper for boot and tests that do not own a workspace lease.
    pub fn apply_validated_workspace_roots_transition(
        &mut self,
        validated: ValidatedWorkspaceRootsTransitionPlan,
    ) -> Result<WorkspaceRootsTransitionOutcome, SearchError> {
        let Some(mut staged) = self.stage_validated_workspace_roots_transition(validated)? else {
            return Ok(WorkspaceRootsTransitionOutcome::Superseded);
        };
        let mut checkpoint = || ControlFlow::Continue(());
        match self.apply_staged_workspace_roots_transition(&mut staged, &mut checkpoint) {
            ControlFlow::Continue(result) => result,
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }
}
