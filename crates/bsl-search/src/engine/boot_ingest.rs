use super::*;

impl SearchEngine {
    /// The files a boot ingest must write, each under the key the store knows it by.
    ///
    /// With a root table configured, the universe is EVERY registered root, walked once through
    /// the shared source-set walk, and the key is decided by the same attribution every other
    /// path uses — the longest matching prefix, not the root the walk entered through. Keying by
    /// the entered root would give a file under a configuration that some extension contains a
    /// second row under that extension's id. De-duplication by key is what keeps one file one
    /// row when roots nest and the walk reaches it twice.
    ///
    /// Without a table the caller is not a workspace daemon but a one-shot indexer (the baseline
    /// publisher, a reference corpus). The contract it gets is the same one stated by
    /// [`Self::set_workspace_root`] — everything found belongs to the configuration — and it is
    /// honoured by giving that caller a one-root table rather than a second way to walk. A walk
    /// of its own would answer "which file is this" differently from the daemon that later reads
    /// the rows: attribution ranks the CANONICAL spelling first, so two names for one file inside
    /// the root are one key to the reader and would have been two to a writer keying by the name
    /// it walked through.
    pub(super) fn boot_ingest_files(&self, root: &Path) -> Vec<(FileKey, std::path::PathBuf)> {
        let walked: Option<Vec<std::path::PathBuf>> = self
            .workspace_roots
            .as_ref()
            .map(|roots| roots.entries().map(|(_, declared)| declared.to_path_buf()).collect());
        self.boot_ingest_files_over(root, walked.as_deref())
    }

    /// The same projection over a chosen subset of the roots to WALK. Attribution still consults
    /// the whole table: roots may nest, so a file found while walking one root can belong to
    /// another, and keying it by the root the walk entered through would give it a second row.
    pub(super) fn boot_ingest_files_over(
        &self,
        root: &Path,
        walk: Option<&[std::path::PathBuf]>,
    ) -> Vec<(FileKey, std::path::PathBuf)> {
        let ephemeral;
        let roots = match self.workspace_roots.as_ref() {
            Some(roots) => roots,
            None => {
                ephemeral = WorkspaceRoots::build(root, root, &[]).0;
                &ephemeral
            }
        };
        let owned: Vec<std::path::PathBuf>;
        let declared: &[std::path::PathBuf] = match walk {
            Some(walk) => walk,
            None => {
                owned = roots.entries().map(|(_, declared)| declared.to_path_buf()).collect();
                &owned
            }
        };
        let set = project_model::SourceSet::scan_in_scope(
            declared,
            roots.excluded(),
            roots.user_excluded(),
        );
        let files = Self::files_from_scan(roots, &set);
        self.record_scanned_spellings(&files);
        files.into_iter().map(|file| (file.key, file.walked)).collect()
    }

    /// Record every scanned file's two spellings, best effort.
    ///
    /// The journal is what a removal has and re-attribution does not; a write that fails
    /// costs the fallback behaviour for those spellings, not the ingest — so the walk is
    /// not failed over it (github#192).
    pub(super) fn record_scanned_spellings(&self, files: &[ScannedWorkspaceFile]) {
        let mut records: Vec<(String, FileKey)> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        for file in files {
            for spelling in [&file.walked, &file.canonical] {
                let rendered = spelling.to_string_lossy().into_owned();
                if !rendered.is_empty() && seen.insert(rendered.clone()) {
                    records.push((rendered, file.key.clone()));
                }
            }
        }
        if let Err(error) = self.store.record_path_spellings("code", &records) {
            tracing::warn!("failed to record the walk's path spellings: {error}");
        }
    }

    /// The corpus a walk describes: every source file it reached, under the key its owning root
    /// gives it. Pure — it reaches no further than the set handed in, so the files it names and
    /// the completeness its caller reads off that same set always describe one traversal.
    ///
    /// De-duplication is by key, and that is what keeps one file one row when roots nest and the
    /// walk arrives twice. It does NOT merge two spellings of one file that attribution keeps
    /// apart: a link leaving every root keeps the name it was walked through, because that name
    /// is the only handle its root has on it.
    pub(super) fn files_from_scan(
        roots: &WorkspaceRoots,
        set: &project_model::SourceSet,
    ) -> Vec<ScannedWorkspaceFile> {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for file in &set.files {
            if file.role != project_model::FileRole::Source {
                continue;
            }
            let Some(key) = roots.root_of(&file.walked, &file.canonical) else {
                continue;
            };
            if !seen.insert(key.clone()) {
                continue;
            }
            files.push(ScannedWorkspaceFile {
                key,
                walked: file.walked.clone(),
                canonical: file.canonical.clone(),
            });
        }
        files
    }

    /// Ingest the corpus of a walk the CALLER performed, for a caller that must also judge that
    /// walk's completeness — the baseline publisher, which may not ship a corpus built from a
    /// tree it could not read whole.
    ///
    /// Taking the scan itself, rather than a ready list of files, is the point: a list could have
    /// come from any traversal, and then the verdict its holder consulted would answer for a
    /// corpus some other traversal produced. Here the files are derived from the very value whose
    /// completeness the caller read.
    pub fn ingest_scanned_fts(
        &mut self,
        set: &project_model::SourceSet,
    ) -> Result<FtsIngest, SearchError> {
        let files = {
            let Some(roots) = self.workspace_roots.as_ref() else {
                return Err(SearchError::Index(
                    "ingesting a scanned source set needs a root table: without one there is no \
                     way to say which root a file belongs to"
                        .into(),
                ));
            };
            Self::files_from_scan(roots, set)
        };
        self.record_scanned_spellings(&files);
        let files: Vec<(FileKey, std::path::PathBuf)> =
            files.into_iter().map(|file| (file.key, file.walked)).collect();
        self.ingest_files_fts(&files)
    }

    pub(super) fn observed_file_hash(
        &self,
        key: &FileKey,
        hash: &[u8],
    ) -> Result<(Option<Vec<u8>>, Reason), SearchError> {
        let stored = self.store.file_hash(&key.root_id, &key.path);
        let reason = lifecycle::hash_reason(
            stored.as_ref().map(|value| value.as_deref()).map_err(|_| ()),
            hash,
        );
        lifecycle::decision(
            self.store.db_path(),
            key,
            reason,
            stored.as_ref().ok().and_then(|value| value.as_deref()),
            Some(hash),
        );
        stored.map(|value| (value, reason))
    }

    /// Whether the plain [`code_chunk::Chunker`] cuts this engine's documents: an embedder
    /// with a token policy cuts them its own way, and that cut needs the embedder.
    pub(super) fn chunks_plainly(&self) -> bool {
        self.embedder.as_ref().and_then(Embedder::token_policy).is_none()
    }

    /// What a boot file costs away from the store: its read, its content hash and, under the
    /// plain chunker, its parse into chunks. Pure, so a pool can draft many files at once
    /// while the store's own thread does only what needs the store. A file whose content
    /// hash is the one `stored` is not parsed: the store's half skips it unchanged, as it
    /// always did before any parse.
    pub(super) fn draft_boot_file(
        file_path: &Path,
        chunk_plainly: bool,
        stored: Option<&[u8]>,
    ) -> DraftedBootFile {
        let content = match stdx::read_gate::read_to_string(file_path) {
            Ok(content) => content,
            Err(error) => return DraftedBootFile::Unread(error),
        };
        let hash = blake3::hash(content.as_bytes());
        let changed = stored != Some(hash.as_bytes());
        let chunks = (chunk_plainly && changed).then(|| code_chunk::Chunker::chunk(&content));
        DraftedBootFile::Read { content, hash, chunks }
    }

    /// The store's half of a boot file: the hash decision and the documents, rendered with
    /// the provider where the file owes graph context. A draft chunked by the plain chunker
    /// is not parsed again; one without chunks is cut here, by the embedder's policy.
    pub(super) fn prepare_drafted_boot_file(
        &self,
        key: &FileKey,
        file_path: &Path,
        draft: DraftedBootFile,
        with_graph_context: bool,
    ) -> Result<PreparedBootFile, SearchError> {
        let (content, hash, drafted_chunks) = match draft {
            DraftedBootFile::Read { content, hash, chunks } => (content, hash, chunks),
            DraftedBootFile::Unread(error) => {
                lifecycle::decision(self.store.db_path(), key, Reason::ReadError, None, None);
                warn!(?file_path, "failed to read file: {error}");
                return Ok(PreparedBootFile::Unread);
            }
        };
        let (stored_hash, reason) = self.observed_file_hash(key, hash.as_bytes())?;
        let had_prior = match stored_hash {
            Some(stored_hash) if stored_hash == hash.as_bytes() => {
                return Ok(PreparedBootFile::Unchanged);
            }
            Some(_) => true,
            None => false,
        };
        let provider =
            if with_graph_context { self.graph_context_provider.as_deref() } else { None };
        let (documents, context_owed) = match drafted_chunks {
            Some(chunks) => {
                crate::document::prepare_indexed_documents_chunked(key, &content, &chunks, provider)
            }
            None => crate::document::prepare_indexed_documents(
                key,
                &content,
                provider,
                self.embedder.as_ref(),
            )?,
        };
        let (chunks, rendered_contexts, source_spans) =
            crate::document::chunks_contexts_and_spans(&documents);
        if chunks.is_empty() {
            return Ok(if had_prior {
                PreparedBootFile::Remove(key.clone(), reason)
            } else {
                PreparedBootFile::Unchanged
            });
        }
        let graph_contexts = with_graph_context.then_some(rendered_contexts);
        Ok(PreparedBootFile::Reindex {
            key: key.clone(),
            reason,
            hash: hash.as_bytes().to_vec(),
            chunks,
            graph_contexts,
            context_owed,
            source_spans,
        })
    }

    pub(super) fn apply_prepared_boot_file_checkpointed(
        &mut self,
        prepared: &PreparedBootFile,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(), SearchError>> {
        if matches!(&prepared, PreparedBootFile::Reindex { .. }) {
            self.invalidate_semantic_coverage();
        }
        match prepared {
            PreparedBootFile::Remove(key, reason) => {
                if checkpoint().is_break() {
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(lifecycle::with_reason(*reason, || {
                    self.store.remove_file_with_token_layout(
                        &key.root_id,
                        &key.path,
                        "code",
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                    )
                }))
            }
            PreparedBootFile::Reindex {
                key,
                hash,
                chunks,
                reason,
                graph_contexts: Some(contexts),
                context_owed,
                source_spans,
            } => {
                match lifecycle::with_reason(*reason, || {
                    self.store.reindex_file_in_collection_checkpointed_with_source_spans(
                        &key.root_id,
                        &key.path,
                        hash,
                        "code",
                        chunks,
                        None,
                        Some(contexts),
                        self.embedder
                            .as_ref()
                            .map(|embedder| (embedder.model_id(), embedder.dim())),
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                        source_spans,
                        checkpoint,
                    )
                }) {
                    // Marked only once the rows exist: a refresh that ran in between would find
                    // no chunks and clear a mark placed ahead of them.
                    Ok(ControlFlow::Continue(_)) if *context_owed => {
                        ControlFlow::Continue(self.owe_graph_contexts([key]))
                    }
                    Ok(ControlFlow::Continue(_)) => ControlFlow::Continue(Ok(())),
                    Ok(ControlFlow::Break(())) => ControlFlow::Break(()),
                    Err(error) => ControlFlow::Continue(Err(error)),
                }
            }
            PreparedBootFile::Reindex {
                key,
                hash,
                chunks,
                reason,
                graph_contexts: None,
                source_spans,
                ..
            } => {
                match lifecycle::with_reason(*reason, || {
                    self.store.reindex_file_in_collection_checkpointed_with_source_spans(
                        &key.root_id,
                        &key.path,
                        hash,
                        "code",
                        chunks,
                        None,
                        None,
                        self.embedder
                            .as_ref()
                            .map(|embedder| (embedder.model_id(), embedder.dim())),
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                        source_spans,
                        checkpoint,
                    )
                }) {
                    Ok(ControlFlow::Continue(_)) => ControlFlow::Continue(Ok(())),
                    Ok(ControlFlow::Break(())) => ControlFlow::Break(()),
                    Err(error) => ControlFlow::Continue(Err(error)),
                }
            }
            PreparedBootFile::Unchanged | PreparedBootFile::Unread => ControlFlow::Continue(Ok(())),
        }
    }

    pub(super) fn ingest_boot_files_fenced<F>(
        &mut self,
        files: &[(FileKey, PathBuf)],
        with_graph_context: bool,
        apply: &mut F,
    ) -> Result<FenceOutcome<FtsIngest>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        self.ingest_boot_files_fenced_by(files, with_graph_context, BOOT_DRAFT_WINDOW, apply)
    }

    /// [`Self::ingest_boot_files_fenced`] with the drafting window given, so a test can
    /// cross window boundaries with a handful of files.
    pub(super) fn ingest_boot_files_fenced_by<F>(
        &mut self,
        files: &[(FileKey, PathBuf)],
        with_graph_context: bool,
        window: stdx::batch::BatchBudget,
        apply: &mut F,
    ) -> Result<FenceOutcome<FtsIngest>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        // The drafting pool lives for this ingest only: its threads' parser caches go with
        // it, as the init thread's own cache went with the init before the pool existed.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(BOOT_DRAFT_THREADS)
            .thread_name(|index| format!("bsl-search-draft-{index}"))
            .build()
            .map_err(|error| warn!("boot ingest drafts on the init thread: {error}"))
            .ok();
        let chunk_plainly = self.chunks_plainly();
        // The hashes the store holds, read once: with them the pool leaves an unchanged
        // file unparsed instead of parsing it for a verdict the store's half then discards.
        let stored: HashMap<FileKey, Vec<u8>> =
            self.store.all_files_in_collection("code")?.into_iter().collect();
        let weighed: Vec<(usize, u64)> = files
            .iter()
            .enumerate()
            .map(|(index, (_, path))| (index, std::fs::metadata(path).map_or(0, |meta| meta.len())))
            .collect();
        let windows = stdx::batch::chunks_by_budget(&weighed, |(_, bytes)| *bytes, window);
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ExplicitRebuild);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            let mut result = FtsIngest { indexed: 0, unread: 0, unread_keys: Vec::new() };
            for window in windows {
                let draft = |(index, _): &(usize, u64)| {
                    let (key, path) = &files[*index];
                    Self::draft_boot_file(path, chunk_plainly, stored.get(key).map(Vec::as_slice))
                };
                let drafts: Vec<DraftedBootFile> = match &pool {
                    Some(pool) => pool.install(|| window.par_iter().map(draft).collect()),
                    None => window.iter().map(draft).collect(),
                };
                if let Some(pool) = &pool {
                    // What a window's parses interned stays with the worker otherwise, and
                    // the next window interns its own: cleared per window, the pool's
                    // caches hold one window's tokens at most.
                    pool.broadcast(|_| syntax::clear_shared_node_cache());
                }
                for ((index, _), draft) in window.iter().zip(drafts) {
                    let (key, path) = &files[*index];
                    let prepared =
                        self.prepare_drafted_boot_file(key, path, draft, with_graph_context)?;
                    if matches!(prepared, PreparedBootFile::Unread) {
                        result.unread_keys.push(key.clone());
                    }
                    if let ControlFlow::Break(refused) =
                        self.ingest_prepared_boot_file(prepared, &mut result, apply)?
                    {
                        return Ok(refused);
                    }
                }
            }
            Ok(FenceOutcome::Applied(result))
        });
        let lifecycle_outcome = match &lifecycle_result {
            Ok(FenceOutcome::Applied(_)) => Outcome::Completed,
            Ok(FenceOutcome::TransientRefusal) => Outcome::Refused,
            Ok(FenceOutcome::Superseded | FenceOutcome::Released) => Outcome::Cancelled,
            Err(_) => Outcome::Failed,
        };
        lifecycle_batch.finish(lifecycle_outcome);
        lifecycle_result
    }

    /// Write one prepared boot file under the fence, counting it into `result`; a fence
    /// refusal comes back as the ingest's own outcome.
    pub(super) fn ingest_prepared_boot_file<F>(
        &mut self,
        prepared: PreparedBootFile,
        result: &mut FtsIngest,
        apply: &mut F,
    ) -> Result<ControlFlow<FenceOutcome<FtsIngest>>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        match prepared {
            PreparedBootFile::Unchanged => {}
            PreparedBootFile::Unread => result.unread += 1,
            prepared => {
                match Self::fenced_checkpointed_value(apply, |checkpoint| {
                    self.apply_prepared_boot_file_checkpointed(&prepared, checkpoint)
                })? {
                    FenceOutcome::Applied(()) => {}
                    FenceOutcome::TransientRefusal => {
                        return Ok(ControlFlow::Break(FenceOutcome::TransientRefusal));
                    }
                    FenceOutcome::Superseded => {
                        return Ok(ControlFlow::Break(FenceOutcome::Superseded));
                    }
                    FenceOutcome::Released => {
                        return Ok(ControlFlow::Break(FenceOutcome::Released))
                    }
                }
                result.indexed += 1;
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    /// Index workspace files for *deferred* embedding: chunk each changed file, attach
    /// its graph context via the configured provider, and persist chunk + FTS rows with a
    /// NULL embedding. The vectors are filled later by
    /// [`Self::embed_pending_chunks_standalone`], which reads back the stored graph
    /// context. Unlike [`Self::index_directory_fts`] this preserves graph context, so the
    /// deferred embeddings are graph-enriched whenever a provider is set — matching what
    /// the synchronous [`Self::index_directory`] would have produced, without blocking on
    /// the embed. Returns the number of files (re)indexed.
    pub fn index_directory_deferred(&mut self, root: &Path) -> Result<usize, SearchError> {
        match self.index_directory_deferred_fenced(root, Self::permit_checkpointed_apply)? {
            FenceOutcome::Applied(ingest) => Ok(ingest.indexed),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all ingest fence cannot refuse")
            }
        }
    }

    pub fn index_directory_deferred_fenced<F>(
        &mut self,
        root: &Path,
        mut apply: F,
    ) -> Result<FenceOutcome<FtsIngest>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let bsl_files = self.boot_ingest_files(root);
        info!(total_files = bsl_files.len(), "scanning BSL files (deferred embedding)");
        let result = match self.ingest_boot_files_fenced(&bsl_files, true, &mut apply)? {
            FenceOutcome::Applied(result) => result,
            FenceOutcome::TransientRefusal => return Ok(FenceOutcome::TransientRefusal),
            FenceOutcome::Superseded => return Ok(FenceOutcome::Superseded),
            FenceOutcome::Released => return Ok(FenceOutcome::Released),
        };
        info!(
            indexed = result.indexed,
            total_chunks = self.store.chunk_count()?,
            "deferred indexing complete"
        );
        Ok(FenceOutcome::Applied(result))
    }

    pub fn index_directory_fts(&mut self, root: &Path) -> Result<usize, SearchError> {
        match self.index_directory_fts_fenced(root, Self::permit_checkpointed_apply)? {
            FenceOutcome::Applied(ingest) => Ok(ingest.indexed),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all ingest fence cannot refuse")
            }
        }
    }

    pub fn index_directory_fts_fenced<F>(
        &mut self,
        root: &Path,
        mut apply: F,
    ) -> Result<FenceOutcome<FtsIngest>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let bsl_files = self.boot_ingest_files(root);
        self.ingest_boot_files_fenced(&bsl_files, false, &mut apply)
    }

    /// Index only the registered roots that have no rows at all yet.
    ///
    /// A warm store skips re-indexing to keep a restart cheap, but "warm" is a per-ROOT fact: a
    /// root declared while the daemon was down has nothing stored, and skipping it would leave it
    /// out of the index until someone edited a file in it. Roots that already have rows are not
    /// walked, read or hashed here, so the restart stays as cheap as it was.
    pub fn index_unindexed_roots_fts(&mut self) -> Result<usize, SearchError> {
        match self.index_unindexed_roots_fts_fenced(Self::permit_checkpointed_apply)? {
            FenceOutcome::Applied(indexed) => Ok(indexed),
            FenceOutcome::TransientRefusal | FenceOutcome::Superseded | FenceOutcome::Released => {
                unreachable!("the permit-all ingest fence cannot refuse")
            }
        }
    }

    pub fn index_unindexed_roots_fts_fenced<F>(
        &mut self,
        mut apply: F,
    ) -> Result<FenceOutcome<usize>, SearchError>
    where
        F: FnMut(
            &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>>,
    {
        let indexed_roots: HashSet<String> = self
            .store
            .all_files_in_collection("code")?
            .into_iter()
            .map(|(key, _hash)| key.root_id)
            .collect();
        let Some(roots) = self.workspace_roots.as_ref() else {
            return Ok(FenceOutcome::Applied(0));
        };
        // Only the unindexed roots are WALKED: a warm root must not be traversed, canonicalised
        // or stat-ed at all, or the per-root skip would cost exactly what it exists to avoid.
        let cold: Vec<std::path::PathBuf> = roots
            .entries()
            .filter(|(id, _)| !indexed_roots.contains(*id))
            .map(|(_, declared)| declared.to_path_buf())
            .collect();
        if cold.is_empty() {
            return Ok(FenceOutcome::Applied(0));
        }
        let files: Vec<(FileKey, std::path::PathBuf)> = self
            .boot_ingest_files_over(Path::new(""), Some(&cold))
            .into_iter()
            .filter(|(key, _)| !indexed_roots.contains(&key.root_id))
            .collect();
        if files.is_empty() {
            return Ok(FenceOutcome::Applied(0));
        }
        Ok(match self.ingest_boot_files_fenced(&files, false, &mut apply)? {
            FenceOutcome::Applied(result) => FenceOutcome::Applied(result.indexed),
            FenceOutcome::TransientRefusal => FenceOutcome::TransientRefusal,
            FenceOutcome::Superseded => FenceOutcome::Superseded,
            FenceOutcome::Released => FenceOutcome::Released,
        })
    }

    pub(super) fn ingest_files_fts(
        &mut self,
        bsl_files: &[(FileKey, std::path::PathBuf)],
    ) -> Result<FtsIngest, SearchError> {
        let lifecycle_batch = Batch::new(self.store.db_path(), Reason::ExplicitRebuild);
        let lifecycle_result = lifecycle_batch.context().in_scope(|| {
            info!(total_files = bsl_files.len(), "scanning BSL files (FTS-only)");

            let mut indexed = 0;
            let mut unread = 0;
            let mut unread_keys = Vec::new();
            for (key, file_path) in bsl_files {
                let content = match stdx::read_gate::read_to_string(file_path) {
                    Ok(c) => c,
                    Err(e) => {
                        lifecycle::decision(
                            self.store.db_path(),
                            key,
                            Reason::ReadError,
                            None,
                            None,
                        );
                        warn!(?file_path, "failed to read file: {e}");
                        unread += 1;
                        unread_keys.push(key.clone());
                        continue;
                    }
                };

                let hash = blake3::hash(content.as_bytes());
                let rel_path = key.path.clone();

                let (stored_hash, reason) = self.observed_file_hash(key, hash.as_bytes())?;
                let had_prior = match stored_hash {
                    Some(stored_hash) => {
                        if stored_hash == hash.as_bytes() {
                            continue;
                        }
                        true
                    }
                    None => false,
                };

                let (documents, context_owed) = crate::document::prepare_indexed_documents(
                    key,
                    &content,
                    self.graph_context_provider.as_deref(),
                    self.embedder.as_ref(),
                )?;
                let (chunks, graph_contexts, source_spans) =
                    crate::document::chunks_contexts_and_spans(&documents);
                if chunks.is_empty() {
                    // The content changed (its hash mismatched above) but now yields no chunks — the
                    // file was gutted to comments/blank while the daemon was down. Any prior chunks are
                    // now stale; leaving them makes a Clean boot false-clean (the vanished symbol is
                    // served forever), and the deletion reconcile does NOT cover this — the file still
                    // EXISTS on disk, so it is never "gone". Remove the stored rows. A file that was
                    // never indexed has nothing to remove and must not gain a spurious zero-chunk row,
                    // so only prior-stored files are touched.
                    if had_prior {
                        lifecycle::with_reason(reason, || {
                            self.store.remove_file_with_token_layout(
                                &key.root_id,
                                &rel_path,
                                "code",
                                self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                            )
                        })?;
                        indexed += 1;
                    }
                    continue;
                }

                match lifecycle::with_reason(reason, || {
                    let mut checkpoint = || ControlFlow::Continue(());
                    self.store.reindex_file_in_collection_checkpointed_with_source_spans(
                        &key.root_id,
                        &rel_path,
                        hash.as_bytes(),
                        "code",
                        &chunks,
                        None,
                        Some(&graph_contexts),
                        self.embedder
                            .as_ref()
                            .map(|embedder| (embedder.model_id(), embedder.dim())),
                        self.embedder.as_ref().and_then(Embedder::token_layout_claim),
                        &source_spans,
                        &mut checkpoint,
                    )
                })? {
                    ControlFlow::Continue(_) => {}
                    ControlFlow::Break(()) => {
                        unreachable!("permit-all ingest checkpoint cannot cancel")
                    }
                }
                // Marked only once the rows exist, so a refresh in between cannot clear it.
                if context_owed {
                    self.owe_graph_contexts([key])?;
                }
                indexed += 1;
            }

            info!(
                indexed,
                unread,
                total_chunks = self.store.chunk_count()?,
                "FTS indexing complete"
            );
            Ok(FtsIngest { indexed, unread, unread_keys })
        });
        let lifecycle_outcome =
            if lifecycle_result.is_ok() { Outcome::Completed } else { Outcome::Failed };
        lifecycle_batch.finish(lifecycle_outcome);
        lifecycle_result
    }
}
