use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use bsl_platform::PlatformDataInner;
use bsl_search::{CorpusId, EmbeddingFailure, IndexProgress, SearchEngine, SearchError};

use super::token_profile::{
    initial_semantic_runtime_status, search_failure, token_profile_failure,
    token_profile_for_bootstrap, OpenedSearchEngine, ReferenceInitError,
};
use super::{Platform, BASELINE_CONNECT_WAIT};
use crate::baseline::{
    BaselineBootstrap, BaselineRuntime, DeferredBaselineRuntime, ExternalBaselineService,
};
use crate::state::types::{SemanticRuntimeStatus, WorkspaceSearchMode};
use crate::state::{ReferenceSearchLifecycle, ReferenceSearchState, SharedState};

/// Writes the verdict a reference-search worker could not write for itself.
///
/// `Loading` reads to the broker as live background work, so a worker that ends without
/// reaching `Ready` or `Failed` — a panic on the way, or the stop path during shutdown —
/// would hold the backend process for good. Every exit leaves a terminal state behind.
struct LoadingVerdict(ReferenceSearchState);

impl Drop for LoadingVerdict {
    fn drop(&mut self) {
        let changed = {
            let mut lifecycle =
                self.0.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if matches!(*lifecycle, ReferenceSearchLifecycle::Loading) {
                *lifecycle = ReferenceSearchLifecycle::Failed {
                    message: "reference search initialization ended without a verdict".to_owned(),
                    reason_code: "worker_gone".to_owned(),
                };
                true
            } else {
                false
            }
        };
        if changed {
            self.0.announce_terminal_lifecycle();
        }
    }
}

struct ReferenceWorkerDone(Arc<(Mutex<bool>, std::sync::Condvar)>);

impl Drop for ReferenceWorkerDone {
    fn drop(&mut self) {
        let (lock, wake) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        wake.notify_all();
    }
}

impl ReferenceSearchState {
    pub(super) fn new(
        project_root: Option<&Path>,
        defer_credentials: bool,
        platform: Platform,
    ) -> Self {
        Self::new_with_reference_cache_and_deferral(
            project_root,
            SharedState::reference_search_db_path().as_deref(),
            defer_credentials,
            platform,
        )
    }

    /// Lite keeps its own help index next to the reference one and never builds a
    /// configured baseline (no PostgreSQL connect, no credential resolver).
    pub(super) fn new_lite(
        embedding_prefixes: crate::state::types::EmbeddingPrefixes,
        reference_cache: Option<&Path>,
        db_lock: Option<Arc<std::fs::File>>,
        lifecycle: ReferenceSearchLifecycle,
        platform: Platform,
    ) -> Self {
        Self {
            platform,
            engine: crate::state::shared_engine(None),
            progress: IndexProgress::new(),
            semantic_runtime: Arc::new(Mutex::new(initial_semantic_runtime_status(
                &embedding_prefixes,
            ))),
            baseline: DeferredBaselineRuntime::absent(),
            baseline_resolution: Arc::new(Mutex::new(None)),
            db_path: reference_cache.map(Path::to_path_buf),
            db_lock,
            embedding_prefixes,
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            stopped: Arc::new(AtomicBool::new(false)),
            stop: crate::state::OwnerStop::default(),
            worker: Arc::new(Mutex::new(None)),
            worker_started: Arc::new(AtomicBool::new(false)),
            worker_done: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            terminal_announced: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn new_with_reference_cache_and_deferral(
        project_root: Option<&Path>,
        reference_cache: Option<&Path>,
        defer_credentials: bool,
        platform: Platform,
    ) -> Self {
        // The process accessor, not `ProjectConfig::load`: the reference corpus is
        // built without a workspace root too, and an external baseline patch has to
        // reach it in both cases.
        let (project_config, mut lifecycle) = match crate::project::config(project_root) {
            Ok(config) => (config, ReferenceSearchLifecycle::Uninitialized),
            Err(error) => {
                tracing::error!(%error, "reference search rejects unreadable project config");
                (
                    None,
                    ReferenceSearchLifecycle::Failed {
                        message: error.to_string(),
                        reason_code: "project_config_error".to_owned(),
                    },
                )
            }
        };
        if matches!(lifecycle, ReferenceSearchLifecycle::Uninitialized) {
            if let Some(root) = project_root {
                if let Some(message) = reference_storage_overlap(root, reference_cache) {
                    tracing::warn!(error = %message, "reference search cache is unavailable; MCP startup continues");
                    lifecycle = ReferenceSearchLifecycle::Failed {
                        message,
                        reason_code: "baseline_unavailable".to_owned(),
                    };
                }
            }
        }
        let token_profile = token_profile_for_bootstrap(project_config.as_ref(), project_root);
        let embedding_prefixes = project_config.as_ref().map_or_else(
            || crate::state::types::EmbeddingPrefixes {
                query: env::var("EMBEDDING_QUERY_PREFIX").unwrap_or_default(),
                document: env::var("EMBEDDING_DOCUMENT_PREFIX").unwrap_or_default(),
                token_profile: token_profile.clone(),
            },
            |config| {
                let embedding = &config.search.baseline.embedding;
                crate::state::types::EmbeddingPrefixes {
                    query: embedding
                        .resolve_query_prefix(env::var("EMBEDDING_QUERY_PREFIX").ok().as_deref()),
                    document: embedding.resolve_document_prefix(
                        env::var("EMBEDDING_DOCUMENT_PREFIX").ok().as_deref(),
                    ),
                    token_profile: token_profile.clone(),
                }
            },
        );
        let mut baseline_resolution = None;
        let bootstrap = if matches!(lifecycle, ReferenceSearchLifecycle::Failed { .. }) {
            None
        } else {
            Some(
                BaselineRuntime::reference_bootstrap(
                    project_config.as_ref(),
                    defer_credentials,
                    platform.as_data(),
                )
                .with_token_layout_claim(
                    SharedState::embedding_config_with_prefixes(Some(&embedding_prefixes))
                        .ok()
                        .flatten()
                        .and_then(|config| {
                            bsl_search::Embedder::new(config.embedder)
                                .token_layout_claim()
                                .map(str::to_owned)
                        }),
                ),
            )
        };
        let baseline = match bootstrap {
            None => DeferredBaselineRuntime::absent(),
            Some(bootstrap) => match bootstrap {
                BaselineBootstrap::Immediate(runtime) => DeferredBaselineRuntime::ready(runtime),
                BaselineBootstrap::Connect(plan) => DeferredBaselineRuntime::spawn(*plan),
                BaselineBootstrap::ResolveCredentials(plan) if defer_credentials => {
                    baseline_resolution = Some(*plan);
                    DeferredBaselineRuntime::pending()
                }
                BaselineBootstrap::ResolveCredentials(plan) => {
                    let baseline = DeferredBaselineRuntime::pending();
                    baseline.start_resolution(*plan);
                    baseline
                }
            },
        };
        Self {
            platform,
            engine: crate::state::shared_engine(None),
            progress: IndexProgress::new(),
            semantic_runtime: Arc::new(Mutex::new(initial_semantic_runtime_status(
                &embedding_prefixes,
            ))),
            baseline,
            baseline_resolution: Arc::new(Mutex::new(baseline_resolution)),
            db_path: reference_cache.map(Path::to_path_buf),
            db_lock: None,
            embedding_prefixes,
            lifecycle: Arc::new(Mutex::new(lifecycle)),
            stopped: Arc::new(AtomicBool::new(false)),
            stop: crate::state::OwnerStop::default(),
            worker: Arc::new(Mutex::new(None)),
            worker_started: Arc::new(AtomicBool::new(false)),
            worker_done: Arc::new((Mutex::new(false), std::sync::Condvar::new())),
            terminal_announced: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn ensure_loading(&self) {
        self.ensure_loading_with_wait(BASELINE_CONNECT_WAIT);
    }

    pub(super) fn ensure_loading_with_wait(&self, baseline_wait: std::time::Duration) {
        let mut lifecycle = self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if !matches!(*lifecycle, ReferenceSearchLifecycle::Uninitialized) {
            return;
        }
        *lifecycle = ReferenceSearchLifecycle::Loading;
        SharedState::set_semantic_runtime_status(
            &self.semantic_runtime,
            initial_semantic_runtime_status(&self.embedding_prefixes),
        );
        drop(lifecycle);

        let state = self.clone();
        let baseline_resolution =
            self.baseline_resolution.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        let worker_done = Arc::clone(&self.worker_done);
        let spawn = std::thread::Builder::new().name("bsl-search-reference-init".to_owned()).spawn(
            move || {
                let _done = ReferenceWorkerDone(worker_done);
                let _verdict = LoadingVerdict(state.clone());
                if state.stopped.load(Ordering::Acquire) {
                    return;
                }
                if let Some(plan) = baseline_resolution {
                    state.baseline.start_resolution(plan);
                }
                while !state.baseline.wait_ready(baseline_wait) {
                    if state.stopped.load(Ordering::Acquire) {
                        return;
                    }
                    tracing::debug!(
                        timeout_ms = baseline_wait.as_millis(),
                        "reference search still waits for configured baseline"
                    );
                }
                let baseline = state.baseline.view();
                let initialization = if baseline
                    .configured
                    .as_ref()
                    .is_some_and(|configured| configured.backend == "postgres")
                    && baseline.external.is_none()
                {
                    Err((
                        baseline
                            .configured
                            .as_ref()
                            .and_then(|configured| configured.issue.clone())
                            .unwrap_or_else(|| {
                                "configured reference baseline is unavailable".to_owned()
                            }),
                        "baseline_unavailable".to_owned(),
                        None,
                    ))
                } else {
                    match state.db_path.as_deref() {
                        Some(db_path) => SharedState::init_reference_search_engine_at(
                            db_path,
                            &state.progress,
                            baseline.external,
                            Some(&state.embedding_prefixes),
                            state.platform.as_data(),
                            Some(Arc::clone(&state.stopped)),
                        ),
                        None => Err((
                            "reference cache path is unavailable".to_owned(),
                            "storage_error".to_owned(),
                            None,
                        )),
                    }
                };
                state.finish_initialization(initialization);
            },
        );
        match spawn {
            Ok(handle) => {
                self.worker_started.store(true, Ordering::Release);
                *self.worker.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
            }
            Err(error) => {
                *self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
                    ReferenceSearchLifecycle::Failed {
                        message: error.to_string(),
                        reason_code: "worker_spawn_failed".to_owned(),
                    };
                self.announce_terminal_lifecycle();
            }
        }
    }

    pub(crate) fn indexing_snapshot(&self) -> crate::indexing::Target {
        use crate::indexing::{Kind, Reason, State, Target};
        if self.stopped.load(Ordering::Acquire) {
            return Target::new(Kind::Reference, State::Cancelled, Some(Reason::Cancelled));
        }
        let Ok(lifecycle) = self.lifecycle.try_lock() else {
            return Target::unknown(Kind::Reference);
        };
        match &*lifecycle {
            ReferenceSearchLifecycle::Uninitialized => {
                Target::new(Kind::Reference, State::Waiting, Some(Reason::Initializing))
            }
            ReferenceSearchLifecycle::Loading => Target::new(Kind::Reference, State::Running, None),
            ReferenceSearchLifecycle::Ready => Target::new(Kind::Reference, State::Ready, None),
            ReferenceSearchLifecycle::Failed { .. } => {
                Target::new(Kind::Reference, State::Failed, Some(Reason::NativeFailure))
            }
        }
    }

    pub(super) fn finish_initialization(
        &self,
        initialization: Result<(SearchEngine, Option<EmbeddingFailure>), ReferenceInitError>,
    ) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        let lock_lifecycle =
            || self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match initialization {
            Ok((engine, embedding_failure)) => {
                let status = token_profile_failure(&self.embedding_prefixes)
                    .or(embedding_failure)
                    .map_or_else(
                        || {
                            SharedState::semantic_runtime_status_for_mode(
                                &engine,
                                &WorkspaceSearchMode::SqliteLocal,
                            )
                        },
                        SemanticRuntimeStatus::EmbeddingFailed,
                    );
                // `Ready` is the claim that the engine is in the slot, so it is made only where
                // the engine reaches it. A refused admission — the daemon stopping, or a
                // poisoned slot — published nothing, and saying ready over an empty slot sends
                // every reader to a profile that cannot answer.
                match self.engine.acquire_for_owner(&self.stop) {
                    Ok(mut slot) => {
                        let mut lifecycle = lock_lifecycle();
                        *slot = Some(engine);
                        SharedState::set_semantic_runtime_status(&self.semantic_runtime, status);
                        *lifecycle = ReferenceSearchLifecycle::Ready;
                    }
                    Err(error) => {
                        let message = format!("reference search engine was not published: {error}");
                        SharedState::set_semantic_runtime_status(
                            &self.semantic_runtime,
                            SemanticRuntimeStatus::Failed(message.clone()),
                        );
                        // The worker ended without putting an engine in the slot, which is what
                        // this code has always named. A new one would reach
                        // `find_docs`/`search_docs` callers as `data.reasonCode`, and the
                        // reference profile is frozen.
                        *lock_lifecycle() = ReferenceSearchLifecycle::Failed {
                            message,
                            reason_code: "worker_gone".to_owned(),
                        };
                    }
                }
            }
            Err((message, reason_code, embedding_failure)) => {
                SharedState::set_semantic_runtime_status(
                    &self.semantic_runtime,
                    embedding_failure.map_or_else(
                        || SemanticRuntimeStatus::Failed(message.clone()),
                        SemanticRuntimeStatus::EmbeddingFailed,
                    ),
                );
                *lock_lifecycle() = ReferenceSearchLifecycle::Failed { message, reason_code };
            }
        }
        self.announce_terminal_lifecycle();
    }

    /// Emit one terminal event after all engine/lifecycle guards are released, so a
    /// listener that observes it can immediately use the published state.
    pub(super) fn announce_terminal_lifecycle(&self) {
        let state = self.lifecycle();
        if !matches!(
            state,
            ReferenceSearchLifecycle::Ready | ReferenceSearchLifecycle::Failed { .. }
        ) {
            return;
        }
        if self.terminal_announced.swap(true, Ordering::AcqRel) {
            return;
        }
        match state {
            ReferenceSearchLifecycle::Ready => tracing::info!("reference search engine ready"),
            ReferenceSearchLifecycle::Failed { reason_code, .. } => {
                tracing::info!(reason_code = %reason_code, "reference search initialization failed")
            }
            ReferenceSearchLifecycle::Uninitialized | ReferenceSearchLifecycle::Loading => {}
        }
    }

    pub(crate) fn lifecycle(&self) -> ReferenceSearchLifecycle {
        self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    /// Never blocks its caller: the broker's serve loop asks this on every tick.
    ///
    /// A contended lock reads as loading for that one tick, which costs an idle countdown.
    /// A poisoned one is forever, so it is stepped over the way [`Self::lifecycle`] and
    /// [`Self::shutdown`] already step over it — reading poison as live background work
    /// would hold the backend process for the rest of its life.
    pub(in crate::state) fn loading(&self) -> bool {
        match self.lifecycle.try_lock() {
            Ok(lifecycle) => matches!(*lifecycle, ReferenceSearchLifecycle::Loading),
            Err(TryLockError::Poisoned(poisoned)) => {
                matches!(*poisoned.into_inner(), ReferenceSearchLifecycle::Loading)
            }
            Err(TryLockError::WouldBlock) => true,
        }
    }

    pub(crate) fn join_worker(&self) {
        if !self.worker_started.load(Ordering::Acquire) {
            return;
        }
        {
            let (lock, wake) = &*self.worker_done;
            let mut done = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*done {
                done = wake.wait(done).unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        let worker = self.worker.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(worker) = worker {
            worker.join().expect("reference search initialization worker panicked");
        }
    }

    pub(in crate::state) fn shutdown(&self) {
        self.stopped.store(true, Ordering::Release);
        // The same call for both: the flag the worker reads between steps, and the release of
        // any wait it is already in.
        self.stop.stop();
        self.baseline.shutdown();
        self.baseline_resolution.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(worker) =
            self.worker.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take()
        {
            let _ = worker.join();
        }
        // The daemon is going and every owner has been told to leave, so the only hold left
        // to wait on is a request's. This is the one acquisition no stop can call off.
        if let Ok(mut engine) = self.engine.take_for_shutdown() {
            *engine = None;
        }
    }
}

pub(super) fn reference_storage_overlap(
    project_root: &Path,
    path: Option<&Path>,
) -> Option<String> {
    let project = match crate::project::at(project_root) {
        Ok(project) => project,
        Err(error) => {
            return Some(format!("cannot validate project for reference storage: {error}"));
        }
    };
    let Some(path) = path else {
        return Some("reference cache path is unavailable".to_owned());
    };
    for candidate in std::iter::once(path).chain(path.parent()) {
        match crate::cache::WorkspaceCacheLayout::overlapping_source_root(&project, candidate) {
            Ok(Some(root)) => {
                return Some(format!(
                    "reference cache {} overlaps source root {}",
                    path.display(),
                    root.display()
                ))
            }
            Ok(None) => {}
            Err(error) => return Some(format!("cannot validate reference cache path: {error}")),
        }
    }
    None
}

pub(super) fn lite_reference_lock_path(db: &Path) -> PathBuf {
    db.with_file_name("lite-reference.lock")
}

fn is_lite_reference_hex_part(part: &str) -> bool {
    part.len() == 16 && part.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Recognise our own `lite-reference-<16hex>[-<16hex>].db` family and its sidecars;
/// unrelated user files with the same prefix are never treated as cache entries.
fn lite_reference_base_name(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    const PREFIX: &[u8] = b"lite-reference-";
    if bytes.len() <= PREFIX.len() || &bytes[..PREFIX.len()] != PREFIX {
        return None;
    }
    let rest = std::str::from_utf8(&bytes[PREFIX.len()..]).ok()?;
    let db_at = rest.find(".db")?;
    let id = &rest[..db_at];
    let tail = &rest[db_at + 3..];
    if !matches!(tail, "" | "-wal" | "-shm" | ".lock" | ".usearch" | ".usearch.json") {
        return None;
    }
    let valid_id = match id.split_once('-') {
        Some((fingerprint, profile)) => {
            is_lite_reference_hex_part(fingerprint) && is_lite_reference_hex_part(profile)
        }
        None => is_lite_reference_hex_part(id),
    };
    valid_id.then(|| format!("lite-reference-{id}.db"))
}

/// Acquire this lite reference DB's shared lock and remove stale lite-reference files that
/// no live session holds. Shared locks let several sessions share one DB while an exclusive
/// try-lock in the cleaner proves no session is using a stale candidate.
pub(super) fn prepare_lite_reference_storage(current: &Path) -> Option<Arc<std::fs::File>> {
    use std::fs::OpenOptions;
    let dir = current.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    let lock_path = lite_reference_lock_path(current);
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    let current_present = current.exists()
        || ["-wal", "-shm", ".usearch", ".usearch.json"].iter().any(|suffix| {
            let mut name = current.file_name().map(std::ffi::OsString::from).unwrap_or_default();
            name.push(suffix);
            current.with_file_name(name).exists()
        });
    if !current_present && lock.try_lock().is_ok() {
        let current_name = current.file_name()?.to_string_lossy().into_owned();
        let mut stale_bases = std::collections::BTreeSet::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(base) = lite_reference_base_name(&name) {
                    if base != current_name {
                        stale_bases.insert(entry.path().with_file_name(base));
                    }
                }
            }
        }
        for base in stale_bases {
            for suffix in ["", "-wal", "-shm", ".usearch", ".usearch.json", ".lock"] {
                let mut stale_name =
                    base.file_name().map(std::ffi::OsString::from).unwrap_or_default();
                stale_name.push(suffix);
                let _ = std::fs::remove_file(base.with_file_name(stale_name));
            }
        }
        lock.unlock().ok()?;
    }
    lock.lock_shared().ok()?;
    Some(Arc::new(lock))
}

impl SharedState {
    pub(super) fn init_reference_search_engine_at(
        db_path: &Path,
        progress: &Arc<IndexProgress>,
        external_baseline: Option<Arc<ExternalBaselineService>>,
        prefixes: Option<&crate::state::types::EmbeddingPrefixes>,
        platform: &PlatformDataInner,
        cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<(SearchEngine, Option<EmbeddingFailure>), ReferenceInitError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| (error.to_string(), "storage_error".to_owned(), None))?;
        }

        let OpenedSearchEngine { mut engine, semantic_failure: open_failure } =
            Self::open_search_engine_with_prefixes(db_path, prefixes)
                .map_err(search_failure)?
                .ok_or_else(|| {
                    (
                        "failed to open reference search engine".to_owned(),
                        "storage_error".to_owned(),
                        None,
                    )
                })?;
        let requested_token_failure = prefixes.and_then(token_profile_failure);
        let initial_failure = open_failure.or(requested_token_failure);
        let embedding_failure = if external_baseline
            .as_ref()
            .is_some_and(|baseline| matches!(baseline.corpus(), CorpusId::Reference))
        {
            if let Some(external_baseline) = external_baseline.as_ref() {
                let model_id = engine.embedding_storage_identity().map(ToOwned::to_owned);
                let dimension = engine.embedding_dimension();
                match external_baseline
                    .load_reference_snapshot_documents(
                        &crate::baseline::uncancellable(),
                        model_id.as_deref(),
                        dimension,
                    )
                    .map_err(crate::baseline::BaselineCall::into_error)
                {
                    Ok(Some(snapshot)) => {
                        if engine.has_semantic() {
                            let cleared = engine
                                .clear_file_hashes_without_embeddings("platform")
                                .unwrap_or(0);
                            if cleared > 0 {
                                tracing::info!(
                                    cleared,
                                    "cleared hashes for reference cache files without embeddings"
                                );
                            }
                        }
                        engine
                            .remove_file("platform://docs", "platform")
                            .map_err(search_failure)?;
                        Self::index_external_reference_docs(&mut engine, progress, snapshot)
                            .map_err(search_failure)?;
                    }
                    Ok(None) => {
                        return Err((
                            "external reference baseline has no resolved snapshot".to_owned(),
                            "baseline_unavailable".to_owned(),
                            None,
                        ));
                    }
                    Err(error) => {
                        return Err(search_failure(error));
                    }
                }
            }
            tracing::info!(
                "external reference baseline is configured; lexical search uses the shared snapshot and semantic cache is synchronized locally"
            );
            initial_failure
        } else {
            Self::index_platform_docs_from(&mut engine, progress, platform, cancelled)
                .map_err(search_failure)?
                .or(initial_failure)
        };
        Ok((engine, embedding_failure))
    }

    fn index_external_reference_docs(
        engine: &mut SearchEngine,
        progress: &Arc<IndexProgress>,
        snapshot: crate::baseline::BaselineSnapshotDocuments,
    ) -> Result<(), SearchError> {
        let version = snapshot.fingerprint.unwrap_or(snapshot.snapshot_id);

        tracing::info!(
            snapshot = %version,
            documents = snapshot.documents.len(),
            shared_embeddings = snapshot.shared_embeddings.len(),
            "synchronizing external reference snapshot into local semantic cache"
        );

        let indexed_files = engine.sync_indexed_documents_in_collection_with_embeddings(
            "platform",
            &snapshot.documents,
            Some(&snapshot.shared_embeddings),
            Some(progress),
        )?;
        if indexed_files > 0 {
            tracing::info!(indexed_files, "external reference docs cached locally");
        } else {
            tracing::info!("external reference docs cache is up to date");
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn clear_reference_docs_cache(engine: &mut SearchEngine) {
        match engine.sync_indexed_documents_in_collection(
            "platform",
            &[] as &[bsl_search::IndexedDocument],
            None,
        ) {
            Ok(removed_files) => {
                if removed_files > 0 {
                    tracing::info!(removed_files, "cleared stale reference docs cache files");
                }
            }
            Err(error) => {
                tracing::warn!("failed to clear stale reference docs cache: {error}");
            }
        }
    }

    /// Keeps the local `platform://docs` document in step with `platform`: the
    /// served corpus replaces it, and no corpus removes it.
    pub(super) fn index_platform_docs_from(
        engine: &mut SearchEngine,
        progress: &Arc<IndexProgress>,
        platform: &PlatformDataInner,
        cancelled: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Option<EmbeddingFailure>, SearchError> {
        if platform.help_origin().is_none() {
            // Only the local help document goes: the same collection may hold an
            // external reference snapshot, which stays.
            if engine.remove_file_if_present("platform://docs", "platform")? {
                tracing::info!(
                    reason = platform.help_missing_reason().unwrap_or("empty corpus"),
                    "no platform help; local platform docs removed from the search index"
                );
            }
            return Ok(None);
        }

        let documents = crate::tools::platform::build_reference_documents_from(platform);

        let fingerprint = crate::reference_documents_fingerprint(&documents);

        tracing::info!(
            types = platform.all_types().len(),
            methods = platform.all_methods().len(),
            global_functions = platform.all_global_functions().len(),
            total_documents = documents.len(),
            "indexing platform reference documentation"
        );

        let outcome = engine.replace_reference_collection_if_stale_cancellable(
            "platform",
            "platform://docs",
            &fingerprint,
            &documents,
            Some(progress),
            cancelled,
        )?;
        if outcome.written {
            tracing::info!(count = documents.len(), "platform docs indexed");
        } else {
            tracing::info!("platform docs unchanged, skipped");
        }
        Ok(outcome.embedding_failure)
    }

    pub(super) fn lite_embedding_prefixes(
        project: &project_model::Project,
        root: &Path,
    ) -> crate::state::types::EmbeddingPrefixes {
        let token_profile = token_profile_for_bootstrap(Some(&project.config), Some(root));
        let embedding = &project.config.search.baseline.embedding;
        crate::state::types::EmbeddingPrefixes {
            query: embedding
                .resolve_query_prefix(env::var("EMBEDDING_QUERY_PREFIX").ok().as_deref()),
            document: embedding
                .resolve_document_prefix(env::var("EMBEDDING_DOCUMENT_PREFIX").ok().as_deref()),
            token_profile,
        }
    }

    pub(super) fn lite_embedding_profile_suffix_for(
        prefixes: &crate::state::types::EmbeddingPrefixes,
    ) -> Option<String> {
        let config = Self::embedding_config_with_prefixes(Some(prefixes)).ok().flatten()?;
        let explicit_dim = config.embedder.dim;
        let embedder = bsl_search::Embedder::new(config.embedder);
        let identity = match explicit_dim {
            Some(dim) => format!("{}:{dim}", embedder.storage_identity()),
            None => format!("{}:native", embedder.storage_identity()),
        };
        Some(blake3::hash(identity.as_bytes()).to_hex()[..16].to_owned())
    }

    #[cfg(test)]
    pub(super) fn lite_embedding_profile_suffix(
        project: &project_model::Project,
        root: &Path,
    ) -> Option<String> {
        let prefixes = Self::lite_embedding_prefixes(project, root);
        Self::lite_embedding_profile_suffix_for(&prefixes)
    }

    fn lite_reference_cache_base() -> Option<PathBuf> {
        if let Some(base) = env::var_os("XDG_CACHE_HOME") {
            let base = PathBuf::from(base);
            if base.is_absolute() {
                return Some(base.join("bsl-analyzer"));
            }
        }
        Self::reference_search_db_path().and_then(|path| path.parent().map(Path::to_path_buf))
    }

    pub(super) fn lite_reference_search_db_path(
        fingerprint: u64,
        profile_suffix: Option<&str>,
    ) -> Option<PathBuf> {
        let base = Self::lite_reference_cache_base()?;
        let name = match profile_suffix {
            Some(suffix) => format!("lite-reference-{fingerprint:016x}-{suffix}.db"),
            None => format!("lite-reference-{fingerprint:016x}.db"),
        };
        Some(base.join(name))
    }

    /// Automatic reference storage. Session preflight checks this before starting a broker.
    pub fn reference_search_db_path() -> Option<PathBuf> {
        if let Some(base) = dirs::cache_dir() {
            return Some(base.join("bsl-analyzer").join("reference-search.db"));
        }

        if let Some(home) = env::var_os("HOME") {
            return Some(PathBuf::from(home).join(".cache/bsl-analyzer/reference-search.db"));
        }

        if let Some(profile) = env::var_os("USERPROFILE") {
            return Some(PathBuf::from(profile).join(".bsl-analyzer/reference-search.db"));
        }

        None
    }
}
