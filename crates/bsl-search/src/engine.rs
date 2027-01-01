mod boot_ingest;
mod context_refresh;
mod embedding_pass;
mod indexing;
mod native_dim;
mod open;
mod overlay;
mod query;
mod roots_transition;
mod workspace_removals;

pub use overlay::ValidatedWorkspaceOverlayPublication;
pub use roots_transition::{
    ValidatedWorkspaceRootsTransitionPlan, WorkspaceRootsTransitionOutcome,
    WorkspaceRootsTransitionPlan, WorkspaceRootsTransitionSeed,
};
#[cfg(test)]
use workspace_removals::vanished_keys_in;
pub use workspace_removals::{
    removed_path_keys, workspace_file_key_in, CarrierCapture, CarrierSnapshot,
};

use crate::document::Document;
use crate::embedder::{Embedder, EmbedderConfig};
use crate::error::SearchError;
use crate::index::VectorIndex;
use crate::lifecycle::{self, Batch, Outcome, Reason};
use crate::local_baseline::LocalStoreBaselineAdapter;
use crate::ports::{ModuleSnapshotSource, SnapshotCatalog, SnapshotContentStore};
use crate::publish::EmbeddingExecutionPolicy;
use crate::resolver::{InMemoryResolvedViewResolver, ResolvedView, ResolvedViewCounts};
use crate::store::{
    ContextRefreshMutation, Store, WorkspaceDriftStoreOutcome, WorkspaceStoreTransition,
    WorkspaceTransitionFile,
};
use crate::workspace_overlay::{
    lexical_hits, normalized_file_hash_for_indexed_documents, semantic_hits, BaselineHashMode,
    OverlayPublicationStaging, PublicationBaseline, PublishOutcome, RefreshPlan,
    WorkspaceOverlayCache, WorkspaceOverlayIndex, WorkspaceOverlayStats,
    WorkspaceTransitionOverlayFile,
};
use crate::workspace_roots::{FileKey, WorkspaceRoots, CONFIGURATION_ROOT_ID};
use crate::{
    semantic_key_for_indexed_document, semantic_text_for_indexed_document,
    BaselineOverlaySearchService, BaselineRef, CorpusId,
};
use rayon::prelude::*;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicI64;
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use tracing::{debug, info, warn};

#[cfg(test)]
std::thread_local! {
    static CONSTRUCTOR_APPLY_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub use crate::progress::{ActivePass, IndexProgress};
use crate::progress::{IndexPassState, IndexPassToken, IndexPhase};

#[derive(Default)]
pub struct SearchConfig {
    pub embedder: EmbedderConfig,
    pub execution: EmbeddingExecutionPolicy,
}

#[derive(Debug, Clone)]
pub struct SearchHit {
    pub collection: String,
    /// The source root the file belongs to; see [`crate::DocumentPath::root_id`].
    pub root_id: String,
    pub file_path: String,
    pub symbol_name: String,
    pub kind: String,
    pub text: String,
    pub line_start: u32,
    pub line_end: u32,
    pub score: f32,
    pub source_span: Option<crate::SourceSpan>,
}

impl SearchHit {
    pub(crate) fn from_document(document: &crate::IndexedDocument, score: f32) -> Self {
        Self {
            source_span: document.source_span.clone(),
            collection: document.collection.clone(),
            root_id: document.root_id.clone(),
            file_path: document.path.clone(),
            symbol_name: document.symbol_name.clone(),
            kind: document.kind.clone(),
            text: document.text.clone(),
            line_start: document.line_start,
            line_end: document.line_end,
            score,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceCollectionReplaceOutcome {
    pub committed_fingerprint: String,
    pub written: bool,
    pub embedding_failure: Option<crate::EmbeddingFailure>,
}

/// Host-neutral outcome of admitting one shared-store mutation through an ownership fence.
#[derive(Debug, PartialEq, Eq)]
pub enum FenceOutcome<T> {
    Applied(T),
    TransientRefusal,
    Superseded,
    Released,
}

#[doc(hidden)]
pub const WORKSPACE_APPLY_BATCH_ROWS: usize = 64;

impl SearchHit {
    pub fn from_lexical(hit: &crate::domain::LexicalHit) -> Self {
        Self {
            collection: hit.collection.clone(),
            root_id: hit.root_id.clone(),
            file_path: hit.path.clone(),
            symbol_name: hit.symbol_name.clone(),
            kind: hit.kind.clone(),
            text: hit.text.clone(),
            line_start: hit.line_start,
            line_end: hit.line_end,
            score: hit.rank,
            source_span: hit.source_span.clone(),
        }
    }

    pub fn to_lexical(&self) -> crate::domain::LexicalHit {
        crate::domain::LexicalHit {
            collection: self.collection.clone(),
            root_id: self.root_id.clone(),
            path: self.file_path.clone(),
            symbol_name: self.symbol_name.clone(),
            kind: self.kind.clone(),
            line_start: self.line_start,
            line_end: self.line_end,
            text: self.text.clone(),
            rank: self.score,
            source_span: self.source_span.clone(),
        }
    }

    pub fn to_semantic(&self) -> crate::domain::SemanticHit {
        crate::domain::SemanticHit {
            collection: self.collection.clone(),
            root_id: self.root_id.clone(),
            path: self.file_path.clone(),
            symbol_name: self.symbol_name.clone(),
            kind: self.kind.clone(),
            line_start: self.line_start,
            line_end: self.line_end,
            score: self.score,
            source_span: self.source_span.clone(),
        }
    }

    pub fn from_merged(hit: crate::merge::MergedHit) -> Self {
        Self {
            collection: hit.collection,
            root_id: hit.root_id,
            file_path: hit.path,
            symbol_name: hit.symbol_name,
            kind: hit.kind,
            text: hit.text.unwrap_or_default(),
            line_start: hit.line_start,
            line_end: hit.line_end,
            score: hit.score,
            source_span: hit.source_span,
        }
    }
}

// Test seam: force the vector eviction of a removal to count as failed, so a test can assert
// that a removal whose vectors stayed in the live index is not reported as a success — and
// that the store row it is selected by outlives the failure. The live index rejects nothing
// on its own: removing an id it does not hold is a no-op there.
#[cfg(test)]
thread_local! {
    // Thread-local on purpose: tests run in parallel, and a process-wide flag would fail
    // removals in whichever unrelated test happened to be running at the time.
    static FORCE_VECTOR_REMOVE_ERROR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// In-memory proof only; all observations are captured by existing work, never by polling.
#[derive(Clone, Copy, Debug, Default)]
pub struct SemanticIndexQualification {
    pub identity_verified: bool,
    pub coverage_complete: bool,
    pub pending_work: bool,
    pub context_pending: bool,
    pub epoch: u64,
}

pub struct SearchEngine {
    store: Store,
    embedder: Option<Embedder>,
    index: VectorIndex,
    dim: usize,
    loaded_reference_fingerprint: Option<String>,
    accepted_native_sidecar: bool,
    semantic_qualification: Cell<SemanticIndexQualification>,
    batch_size: usize,
    concurrency: usize,
    workspace_roots: Option<WorkspaceRoots>,
    workspace_roots_epoch: u64,
    workspace_overlay_cache: Mutex<WorkspaceOverlayCache>,
    workspace_baseline_hash_mode: BaselineHashMode,
    /// Whether this engine serves an EXTERNAL (remote) baseline through the persisted
    /// manifest. The manifest is a persistent warm-cache that deliberately survives a mode
    /// switch, so its mere presence proves nothing: every manifest-path dispatch and every
    /// baseline-evidence decision must consult this flag, not the table.
    serves_external_baseline: bool,
    /// Optional graph-context provider (dependency-inverted via
    /// [`crate::ports::GraphContextProvider`]). When set, code chunks are enriched
    /// with their outbound graph context before embedding. `None` keeps embeddings
    /// graph-free.
    graph_context_provider: Option<Arc<dyn crate::ports::GraphContextProvider>>,
    /// Optional resident-host snapshot source (dependency-inverted via
    /// [`crate::ports::ModuleSnapshotSource`]). When set, the overlay's incremental reindex
    /// chunks the resident's shared parse instead of parsing the file itself. `None` keeps the
    /// pure disk read+parse path.
    module_snapshot_source: Option<Arc<dyn ModuleSnapshotSource>>,
}

/// What the workspace overlay still owes a reader, as one consistent read. See
/// [`SearchEngine::workspace_overlay_debt`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceOverlayDebt {
    /// Whether a full pass has ever built the overlay. Before it has, the overlay answers no
    /// query and owes every change on disk — a fact the counts below cannot express.
    pub initialized: bool,
    /// Dirty marks a point refresh could answer now.
    pub pending: usize,
    /// Keys proven present but not read back yet.
    pub unread: usize,
}

/// The overlay retry driver's condition signals, read without side effects by
/// [`SearchEngine::workspace_overlay_retry_signals`]. Any nonzero/true field means the
/// overlay owes another Embed pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverlayRetrySignals {
    pub initialized: bool,
    pub needs_full_rescan: bool,
    pub pending_dirty_paths: usize,
    pub unembedded_entries: usize,
    pub unread_keys: usize,
}

impl OverlayRetrySignals {
    /// Whether any signal demands a pass: the first pass has not happened, removals were
    /// withheld or a persist failed, entries lack vectors, or proven-present files stayed
    /// unread. Dirty marks alone do not: they are the point refresh's to answer, and the
    /// entries it settles without vectors are what this pass then catches up.
    pub fn demands_a_pass(&self) -> bool {
        self.demands_a_pass_with_semantic(true)
    }

    /// Whether a pass is due given whether this engine can embed at all. Without an embedder,
    /// entries that lack vectors are a permanent fact rather than work; everything lexical (the
    /// first pass, withheld removals, unread keys) still demands one.
    pub fn demands_a_pass_with_semantic(&self, has_semantic: bool) -> bool {
        !self.initialized
            || self.needs_full_rescan
            || self.unread_keys > 0
            || (has_semantic && self.unembedded_entries > 0)
    }
}

/// Outcome of [`SearchEngine::refresh_dirty_contexts`]: how many context-dirty paths
/// were processed (marks cleared) and how many chunks had their context re-rendered
/// (and embedding cleared) as a result.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ContextRefreshStats {
    pub paths_marked: usize,
    pub paths_cleared: usize,
    pub chunks_updated: usize,
    /// Chunks whose live embedding was cleared (set NULL) as part of the re-render, so
    /// the caller knows a background re-embed pass is warranted. Equal to
    /// `chunks_updated` today (every re-render clears the embedding), tracked separately
    /// so the "kick the embed pass" decision reads an explicit signal, not a coincidence.
    pub cleared_embeddings: usize,
    /// Keys whose context obligation was HANDED to their overlay record instead of being
    /// satisfied here: the record is the surface that serves those keys' chunks (a locally edited
    /// file, or a file the store has not stored at all), and only the point path rebuilds it —
    /// from the provider the cache holds now. Each one had its record marked dirty in this pass;
    /// the context mark is cleared in the same pass, so the obligation is never unowned between
    /// the two.
    pub paths_transferred: usize,
}

impl SearchEngine {
    pub fn has_semantic(&self) -> bool {
        self.embedder.is_some()
    }

    pub fn embedding_model(&self) -> Option<&str> {
        self.embedder.as_ref().map(Embedder::model)
    }

    pub fn embedding_storage_identity(&self) -> Option<&str> {
        self.embedder.as_ref().map(Embedder::storage_identity)
    }

    /// Whether persisted local vectors may be used with this engine's embedding profile.
    /// A matching profile claim is required for profile identities; an unclaimed legacy
    /// wire-model id remains accepted by the store's compatibility rule.
    pub fn embedding_profile_matches(&self) -> Result<bool, SearchError> {
        let Some(embedder) = &self.embedder else { return Ok(false) };
        self.store.embedding_profile_matches(embedder.storage_identity(), embedder.dim())
    }

    pub fn embedding_profile(&self) -> Option<(&str, &str, usize)> {
        self.embedder.as_ref().and_then(|embedder| {
            (embedder.storage_identity() != embedder.model()).then_some((
                embedder.model(),
                embedder.storage_identity(),
                embedder.dim(),
            ))
        })
    }

    pub fn embedding_dimension(&self) -> Option<usize> {
        self.embedder.as_ref().map(Embedder::dim)
    }

    pub fn embed_query(&self, query: &str) -> Result<Vec<f32>, SearchError> {
        let embedder = self.embedder.as_ref().ok_or_else(|| {
            SearchError::Index(
                "semantic search not available: configure EMBEDDING_URL to enable embeddings"
                    .to_owned(),
            )
        })?;
        embedder.embed(query)
    }

    /// The embedder configuration of this engine, if semantic search is configured. The warmup
    /// thread clones this under a brief lock so it can build a standalone embedder for the
    /// lock-free embedding pass.
    pub fn embedder_config(&self) -> Option<EmbedderConfig> {
        self.embedder.as_ref().map(Embedder::config)
    }

    /// The path of this engine's SQLite database, for reopening a standalone connection off-lock.
    pub fn db_path(&self) -> &Path {
        self.store.db_path()
    }

    /// The injected graph-context provider, cloned for the standalone overlay prime so its
    /// embeddings are graph-enriched exactly like an in-engine refresh.
    pub fn graph_context_provider(&self) -> Option<Arc<dyn crate::ports::GraphContextProvider>> {
        self.graph_context_provider.clone()
    }

    /// Configured batch size for embedding requests on this engine.
    pub fn embedding_batch_size(&self) -> usize {
        self.batch_size.max(1)
    }

    /// Clone the configured embedder (rebuilds its HTTP agents from config), so the request path
    /// can embed the query *without* holding the engine lock. `None` when semantic is unconfigured.
    pub fn embedder_clone(&self) -> Option<Embedder> {
        self.embedder.clone()
    }

    pub fn chunk_count(&self) -> Result<usize, SearchError> {
        self.store.chunk_count()
    }

    pub fn file_count(&self) -> Result<usize, SearchError> {
        self.store.file_count()
    }

    /// Startup identity proof only: a SQLite BLOB rebuild does not prove model provenance.
    pub fn semantic_index_qualification(&self) -> SemanticIndexQualification {
        self.semantic_qualification.get()
    }

    /// Capture the existing boot count results. Failed reads cannot prove an empty scope.
    pub fn observe_semantic_boot_coverage(&self, chunks: Option<usize>, embeddings: Option<usize>) {
        let mut evidence = self.semantic_qualification.get();
        evidence.coverage_complete = matches!((chunks, embeddings), (Some(chunks), Some(embeddings)) if chunks == embeddings && self.index.len() >= chunks);
        evidence.pending_work =
            matches!((chunks, embeddings), (Some(chunks), Some(embeddings)) if chunks > embeddings);
        self.semantic_qualification.set(evidence);
    }

    fn invalidate_semantic_coverage(&self) {
        let mut evidence = self.semantic_qualification.get();
        if let Some(epoch) = evidence.epoch.checked_add(1) {
            evidence.epoch = epoch;
        } else {
            evidence.identity_verified = false;
        }
        evidence.coverage_complete = false;
        evidence.pending_work = true;
        self.semantic_qualification.set(evidence);
    }

    /// Called after a fully successful native pass and live installation, for its captured epoch.
    pub fn observe_semantic_publication(&self, epoch: u64) {
        let mut evidence = self.semantic_qualification.get();
        if evidence.epoch != epoch {
            return;
        }
        if !evidence.identity_verified {
            let Some(embedder) = self.embedder.as_ref() else { return };
            let Some(claim) = embedder.token_layout_claim() else { return };
            let qualifies = self
                .store
                .embedding_profile_matches(embedder.storage_identity(), self.dim)
                .unwrap_or(false)
                && self.store.token_layout_claim_matches(claim).unwrap_or(false)
                && self
                    .store
                    .chunk_count()
                    .ok()
                    .zip(self.store.embedding_count_by_collection("code").ok())
                    .is_some_and(|(chunks, embeddings)| {
                        chunks == embeddings && chunks == self.index.len()
                    });
            if !qualifies {
                return;
            }
            evidence.identity_verified = true;
        }
        if evidence.identity_verified {
            evidence.coverage_complete = true;
            evidence.pending_work = false;
            self.semantic_qualification.set(evidence);
        }
    }

    pub fn accepted_native_sidecar(&self) -> bool {
        self.accepted_native_sidecar
    }

    pub fn vector_count(&self) -> usize {
        self.index.len()
    }

    pub fn embedding_count_by_collection(&self, collection: &str) -> Result<usize, SearchError> {
        self.store.embedding_count_by_collection(collection)
    }

    pub fn load_indexed_documents(
        &self,
        collection: Option<&str>,
    ) -> Result<Vec<crate::IndexedDocument>, SearchError> {
        self.store.load_indexed_documents(collection)
    }

    pub fn clear_file_hashes(&self, collection: &str) -> Result<usize, SearchError> {
        self.store.clear_file_hashes(collection)
    }

    pub fn clear_file_hashes_without_embeddings(
        &self,
        collection: &str,
    ) -> Result<usize, SearchError> {
        self.store.clear_file_hashes_without_embeddings(collection)
    }

    /// [`Self::remove_file`] when the file is indexed; `false` (and no index
    /// rebuild) when there is nothing to remove.
    pub fn remove_file_if_present(
        &mut self,
        rel_path: &str,
        collection: &str,
    ) -> Result<bool, SearchError> {
        if self.store.file_hash(CONFIGURATION_ROOT_ID, rel_path)?.is_none() {
            return Ok(false);
        }
        self.remove_file(rel_path, collection)?;
        Ok(true)
    }

    pub fn remove_file(&mut self, rel_path: &str, collection: &str) -> Result<(), SearchError> {
        self.store.remove_file_with_token_layout(
            CONFIGURATION_ROOT_ID,
            rel_path,
            collection,
            self.embedder.as_ref().and_then(Embedder::token_layout_claim),
        )?;
        self.invalidate_reference_stamp(collection)?;
        self.index = Self::build_persisted_index(&self.store, self.dim, self.embedder.as_ref())?;
        self.observe_live_index("live_index_replaced", Reason::ExplicitRebuild, Outcome::Completed);
        Ok(())
    }
}

/// One file a walk reached, with both spellings attribution had: the walked path is what a
/// caller reads and what a removal arrives as; the canonical one is its counterpart under
/// the target (github#192).
#[derive(Debug, Clone)]
pub(crate) struct ScannedWorkspaceFile {
    pub(crate) key: FileKey,
    pub(crate) walked: PathBuf,
    pub(crate) canonical: PathBuf,
}

/// What a batch removal did: the count each caller reports, and the first fault, kept so a
/// batch can finish every independent key and still fail as a whole.
#[derive(Default)]
struct RemovedBatch {
    removed: usize,
    failed: usize,
    first_error: Option<SearchError>,
}

/// What one FTS ingest did, and what it could not do.
///
/// `unread` counts files the WALK reached and classified as source but whose bytes could not be
/// read — a permission change, a file removed between the walk and the read, bytes that are not
/// UTF-8. The walk's own counters cannot see this: `stat` needs no read permission, so such a
/// file is enumerated and counted as healthy. A caller that must not stand behind an incomplete
/// corpus has to ask separately, which is why the count travels instead of only being logged.
#[derive(Debug, PartialEq, Eq)]
pub struct FtsIngest {
    pub indexed: usize,
    pub unread: usize,
    pub unread_keys: Vec<FileKey>,
}

/// Files a boot ingest drafts at once before writing them: the drafts in flight — texts and
/// their chunks — are the ingest's peak memory and scale with the window's bytes, so both
/// are capped, the way a diagnostics sweep caps its chunk.
const BOOT_DRAFT_WINDOW: stdx::batch::BatchBudget =
    stdx::batch::BatchBudget::files(512).with_bytes(32 << 20);

/// Drafting threads of a boot ingest. The drafts are a third of the ingest's work and
/// the graph build runs beside it on every core; a few threads finish them well ahead of
/// the single writer without taking the build's cores for long.
const BOOT_DRAFT_THREADS: usize = 8;

/// A boot file as the drafting pool leaves it: read and hashed, chunked when the plain
/// chunker cuts this engine's documents, or the read's error.
enum DraftedBootFile {
    Unread(std::io::Error),
    Read { content: String, hash: blake3::Hash, chunks: Option<Vec<code_chunk::Chunk>> },
}

enum PreparedBootFile {
    Unchanged,
    Unread,
    Remove(FileKey, Reason),
    Reindex {
        key: FileKey,
        reason: Reason,
        hash: Vec<u8>,
        chunks: Vec<code_chunk::Chunk>,
        graph_contexts: Option<Vec<Option<String>>>,
        /// Some context failed to render; the file owes a re-render once written.
        context_owed: bool,
        source_spans: Vec<Option<crate::SourceSpan>>,
    },
}

struct FileTask {
    key: FileKey,
    reason: Reason,
    hash: Vec<u8>,
    chunks: Vec<code_chunk::Chunk>,
    texts: Vec<String>,
    embedding_slots: Vec<usize>,
    reuse_candidates: Vec<Option<crate::store::ReusableEmbedding>>,
    reuse_plan: crate::store::ReusableEmbeddingPlan,
    ranges: Vec<std::ops::Range<usize>>,
    preparation_error: Option<SearchError>,
    /// Per-chunk graph context (parallel to `chunks`), persisted so a later
    /// reconstruction-from-storage re-embeds with the same enriched text.
    graph_contexts: Vec<Option<String>>,
    /// Some context failed to render; the file owes a re-render once written.
    context_owed: bool,
    source_spans: Vec<Option<crate::SourceSpan>>,
}

struct FileResult {
    key: FileKey,
    reason: Reason,
    hash: Vec<u8>,
    chunks: Vec<code_chunk::Chunk>,
    graph_contexts: Vec<Option<String>>,
    context_owed: bool,
    source_spans: Vec<Option<crate::SourceSpan>>,
    reuse_candidates: Vec<Option<crate::store::ReusableEmbedding>>,
    embeddings: Result<Vec<Vec<f32>>, SearchError>,
}

#[cfg(test)]
mod walk_ownership {
    /// The engine must not walk the tree itself. The walk policy — which links are followed,
    /// how an error is classified, which spelling a file is keyed by — lives in `project-model`
    /// and `WorkspaceRoots`, and a private traversal here diverges from it silently: the corpus
    /// it produces answers to a completeness verdict some other traversal computed.
    ///
    /// The ban names the traversal APIs rather than the word, so a mention in prose cannot fail
    /// the gate, and it covers `read_dir` as well as the walk crate: a hand-rolled recursion is
    /// the same divergence wearing different letters.
    #[test]
    fn the_engine_does_not_carry_its_own_tree_walk() {
        // Test code walks legitimately (a stand has to build and probe trees), so the ban
        // covers production only. The helper removes every `#[cfg(test)]` element rather than
        // cutting at the first one, and normalises the checkout's line endings.
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut sources = vec![("engine.rs".to_owned(), include_str!("engine.rs").to_owned())];
        for entry in std::fs::read_dir(src_dir.join("engine")).expect("list src/engine") {
            let path = entry.expect("dir entry").path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
            if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
                let text = std::fs::read_to_string(&path).expect("read engine submodule");
                sources.push((format!("engine/{name}"), text));
            }
        }
        let mut saw_ingest_scanned_fts = false;
        for (label, raw) in &sources {
            let production = test_utils::production_source::production_source(raw);
            if production.contains("fn ingest_scanned_fts") {
                saw_ingest_scanned_fts = true;
            }
            for needle in [["walk", "dir::Walk", "Dir"].concat(), ["read", "_dir("].concat()] {
                assert!(
                    !production.contains(&needle),
                    "{label} must reach the filesystem through project_model::SourceSet::scan, \
                     not through its own traversal ({needle})"
                );
            }
        }
        assert!(
            saw_ingest_scanned_fts,
            "the production/test cut moved; this gate scans only what it can prove it scanned"
        );
    }
}

#[cfg(test)]
mod retry_signal_ownership {
    use super::OverlayRetrySignals;

    /// Dirty marks belong to the point path and its own owner. A mark alone is no work for the
    /// embedding driver, whose pass is a whole plan: counting marks as its work would run one
    /// per edit and race the point path for the same keys.
    #[test]
    fn marks_alone_demand_no_embedding_pass() {
        let clean = OverlayRetrySignals {
            initialized: true,
            needs_full_rescan: false,
            pending_dirty_paths: 0,
            unembedded_entries: 0,
            unread_keys: 0,
        };
        let marked = OverlayRetrySignals { pending_dirty_paths: 3, ..clean };
        assert!(!marked.demands_a_pass(), "a dirty mark started a whole embedding pass");
        assert!(OverlayRetrySignals { unembedded_entries: 1, ..clean }.demands_a_pass());
        assert!(OverlayRetrySignals { initialized: false, ..clean }.demands_a_pass());
    }
}

#[cfg(test)]
mod lifecycle_tests;

#[cfg(test)]
mod tests {
    /// Bound of a wait for an event that a regression would never deliver; a hang watchdog,
    /// not a latency measure.
    const HANG_WATCHDOG: std::time::Duration =
        test_utils::wait::hang_guard(std::time::Duration::from_secs(60));

    fn wait_test_child(
        mut child: std::process::Child,
        deadline: std::time::Instant,
    ) -> std::io::Result<std::process::ExitStatus> {
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok(status);
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = std::thread::Builder::new()
                    .name("bsl-search-test-reaper".to_owned())
                    .spawn(move || {
                        let _ = child.wait();
                    });
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "reference writer child did not exit",
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A pause is reversible, and that is all it is. Held past the end of the pass it paused —
    /// an ordering nothing reaches today and nothing forbade either — a guard that raised the
    /// flag unconditionally left it raised for good, pinning the resident process the flag
    /// keeps alive.
    #[test]
    fn a_pause_outliving_its_pass_leaves_the_flag_down() {
        let progress = std::sync::Arc::new(crate::IndexProgress::default());
        let paused = {
            let _active = progress.begin_pass();
            assert!(progress.is_active(), "the pass is working");
            let paused = progress.pause_pass();
            assert!(!progress.is_active(), "a pause is not work");
            paused
        };
        assert!(
            !progress.is_active(),
            "the pass ended, so the flag is down however the guards were dropped",
        );
        drop(paused);
        assert!(
            !progress.is_active(),
            "a pause that outlived its pass raised the flag nothing will ever lower",
        );
    }
    use super::{
        BaselineHashMode, FenceOutcome, IndexProgress, SearchEngine, WorkspaceRoots,
        CONSTRUCTOR_APPLY_ACTIVE, FORCE_VECTOR_REMOVE_ERROR, WORKSPACE_APPLY_BATCH_ROWS,
    };
    use crate::key_carriers::KeyCarrier;
    use crate::ports::{SnapshotCatalog, SnapshotContentStore};
    use crate::workspace_roots::{FileKey, CONFIGURATION_ROOT_ID};
    use crate::{BaselineRef, CorpusId, Document, IndexedDocument, SearchError, Snapshot};
    use crate::{
        Chunk, ChunkKind, Embedder, EmbedderConfig, EmbeddingExecutionPolicy, SearchConfig,
        SourceSpan, Store, TokenPolicy,
    };
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::fs;
    use std::ops::ControlFlow;
    use std::path::{Path, PathBuf};

    #[test]
    fn token_layout_corruption_falls_back_to_fts_without_mutating_rows() {
        let Ok(tokenizer_path) = std::env::var("USER2_TOKENIZER_JSON") else { return };
        const TOKENIZER_SHA256: &str =
            "80d0433a2cfc55a4561b0e98b6f822decc48c9d457db498837223f9385ef3aff";
        let token_policy =
            TokenPolicy::load(Path::new(&tokenizer_path), TOKENIZER_SHA256, 8192).unwrap();
        let config = || SearchConfig {
            embedder: EmbedderConfig {
                dim: Some(2),
                token_policy: Some(token_policy.clone()),
                ..EmbedderConfig::default()
            },
            execution: EmbeddingExecutionPolicy::default(),
        };
        let embedder = Embedder::new(config().embedder);
        let claim = embedder.token_layout_claim().unwrap().to_owned();
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("claimed-corrupt.db");
        let mut store = Store::open(&db_path).unwrap();
        let text = "Procedure Original()\n// DistinctiveLexicalNeedle\nEndProcedure";
        let chunk = Chunk {
            kind: ChunkKind::Procedure,
            name: "Original".to_owned(),
            is_export: false,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 3,
            text: text.to_owned(),
        };
        store
            .reindex_file_with_identity_and_source_spans(
                "root",
                "Module.bsl",
                b"stable-hash",
                &[chunk],
                Some(&[vec![1.0, 0.0]]),
                None,
                embedder.model_id(),
                2,
                Some(&claim),
                &[Some(SourceSpan {
                    parent_symbol: "Original".to_owned(),
                    byte_start: 0,
                    byte_end: text.len() as u32,
                    parent_byte_start: 0,
                    parent_byte_end: text.len() as u32,
                    part_index: 1,
                    part_count: 1,
                })],
            )
            .unwrap();
        drop(store);
        let connection = rusqlite::Connection::open(&db_path).unwrap();
        connection.execute("UPDATE chunk_source_spans SET part_index = 0", []).unwrap();
        drop(connection);

        let before = Store::open_existing(&db_path).unwrap();
        let before_counts = (before.file_count().unwrap(), before.chunk_count().unwrap());
        drop(before);
        let outcome =
            SearchEngine::new_fenced(&db_path, config(), SearchEngine::permit_checkpointed_apply)
                .unwrap();
        let FenceOutcome::Applied(engine) = outcome else {
            panic!("permit-all startup should return the FTS fallback")
        };
        assert!(!engine.has_semantic());
        assert_eq!(engine.index.len(), 0, "fallback must not read vectors into HNSW");
        assert_eq!(
            engine.text_search("DistinctiveLexicalNeedle", 10, Some("code")).unwrap().len(),
            1
        );
        assert_eq!(
            (engine.store().file_count().unwrap(), engine.store().chunk_count().unwrap()),
            before_counts,
            "claim validation must keep pre-existing rows intact"
        );

        let overlay = SearchEngine::semantic_overlay_only_fenced(
            &db_path,
            config(),
            SearchEngine::permit_checkpointed_apply,
        )
        .unwrap();
        let FenceOutcome::Applied(engine) = overlay else {
            panic!("permit-all startup should return the FTS fallback")
        };
        assert!(!engine.has_semantic());
        assert_eq!(engine.index.len(), 0, "fallback must not read vectors into HNSW");
        assert_eq!(
            engine.text_search("DistinctiveLexicalNeedle", 10, Some("code")).unwrap().len(),
            1
        );
        assert_eq!(
            (engine.store().file_count().unwrap(), engine.store().chunk_count().unwrap()),
            before_counts
        );
    }

    /// Opt-in proof over a caller-prepared, already-indexed corpus. The test is inert unless all
    /// required paths are explicitly provided; it opens the Store read-only and never rebuilds it.
    #[test]
    fn optional_token_layout_corpus_store_source_coverage() {
        let (Ok(workspace), Ok(configuration), Ok(store_path)) = (
            std::env::var("BSL_TOKEN_LAYOUT_COVERAGE_WORKSPACE"),
            std::env::var("BSL_TOKEN_LAYOUT_COVERAGE_CONFIGURATION"),
            std::env::var("BSL_TOKEN_LAYOUT_COVERAGE_STORE"),
        ) else {
            return;
        };
        let extensions = std::env::var_os("BSL_TOKEN_LAYOUT_COVERAGE_EXTENSIONS")
            .as_deref()
            .map(std::env::split_paths)
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();
        let workspace = PathBuf::from(workspace);
        let configuration = PathBuf::from(configuration);
        let (roots, rejected) =
            crate::WorkspaceRoots::build(&workspace, &configuration, &extensions);
        assert!(rejected.is_empty(), "coverage roots must match production root ownership");
        let declared = roots.entries().map(|(_, path)| path.to_path_buf()).collect::<Vec<_>>();
        let scan = project_model::SourceSet::scan_excluding(&declared, roots.excluded());
        assert!(scan.clean(), "source coverage requires a complete source walk");
        let files = SearchEngine::files_from_scan(&roots, &scan);
        let store = Store::open_reader(Path::new(&store_path)).unwrap();
        let documents = store.load_indexed_documents(Some("code")).unwrap();
        let mut documents_by_file = HashMap::<FileKey, Vec<IndexedDocument>>::new();
        for document in documents {
            documents_by_file
                .entry(FileKey::new(&document.root_id, &document.path))
                .or_default()
                .push(document);
        }

        let mut expected = HashSet::new();
        for file in &files {
            let key = &file.key;
            let source = fs::read_to_string(&file.walked).unwrap();
            for parent in crate::Chunker::source_chunks(&source) {
                let identity = (
                    key.clone(),
                    parent.chunk.name,
                    parent.source_byte_start,
                    parent.source_byte_end,
                );
                assert!(expected.insert(identity), "AST parent identity must be unique");
            }
        }

        let mut actual = HashSet::new();
        for file in &files {
            let key = &file.key;
            let source = fs::read_to_string(&file.walked).unwrap();
            let mut groups = HashMap::<(String, u32, u32), Vec<IndexedDocument>>::new();
            for document in documents_by_file.remove(key).unwrap_or_default() {
                let span = document.source_span.as_ref().expect("token rows need provenance");
                groups
                    .entry((
                        span.parent_symbol.clone(),
                        span.parent_byte_start,
                        span.parent_byte_end,
                    ))
                    .or_default()
                    .push(document);
            }

            for ((parent_symbol, parent_start, parent_end), mut parts) in groups {
                let identity = (key.clone(), parent_symbol.clone(), parent_start, parent_end);
                assert!(actual.insert(identity), "a parent may be persisted only once");
                parts.sort_by_key(|document| document.source_span.as_ref().unwrap().byte_start);
                let part_count = parts[0].source_span.as_ref().unwrap().part_count;
                assert_eq!(parts.len(), part_count as usize);
                assert_eq!(parts[0].source_span.as_ref().unwrap().byte_start, parent_start);
                assert_eq!(
                    parts.last().unwrap().source_span.as_ref().unwrap().byte_end,
                    parent_end
                );
                for (index, document) in parts.iter().enumerate() {
                    let span = document.source_span.as_ref().unwrap();
                    assert_eq!(span.parent_symbol, parent_symbol);
                    assert_eq!(
                        (span.parent_byte_start, span.parent_byte_end),
                        (parent_start, parent_end)
                    );
                    assert_eq!(span.part_index, index as u32 + 1);
                    assert_eq!(span.part_count, part_count);
                    assert_eq!(
                        document.text,
                        source[span.byte_start as usize..span.byte_end as usize],
                        "persisted source text must be the exact original byte slice"
                    );
                    if let Some(next) = parts.get(index + 1) {
                        assert_eq!(span.byte_end, next.source_span.as_ref().unwrap().byte_start);
                    }
                }
            }
        }
        assert_eq!(actual, expected, "every AST parent, including module headers, is covered once");
        assert!(
            documents_by_file.is_empty(),
            "store contains source files outside the configured roots"
        );
    }
    use std::sync::Arc;

    fn baseline_manifest(snapshot: &str, rows: usize) -> crate::WorkspaceBaselineManifest {
        crate::WorkspaceBaselineManifest {
            snapshot_id: snapshot.to_owned(),
            snapshot_fingerprint: Some(format!("{snapshot}-fingerprint")),
            files: (0..rows)
                .map(|index| crate::BaselineManifestFile {
                    collection: "code".to_owned(),
                    root_id: CONFIGURATION_ROOT_ID.to_owned(),
                    path: format!("File{index}.bsl"),
                    file_fingerprint: format!("fingerprint-{index}"),
                    document_count: 1,
                    file_object_id: format!("object-{index}"),
                })
                .collect(),
        }
    }

    #[test]
    fn manifest_and_fingerprint_transitions_checkpoint_and_rollback() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        let original = baseline_manifest("original", 1);
        engine.store().save_baseline_manifest(&original).unwrap();

        let replacement = baseline_manifest("replacement", WORKSPACE_APPLY_BATCH_ROWS + 1);
        let mut checkpoints = 0;
        let interrupted = engine
            .store()
            .save_baseline_manifest_checkpointed(&replacement, &mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap();
        assert!(interrupted.is_break());
        assert_eq!(
            engine.store().load_baseline_manifest().unwrap().unwrap().snapshot_id,
            "original"
        );

        engine.store().save_baseline_manifest(&replacement).unwrap();
        checkpoints = 0;
        let interrupted = engine
            .store()
            .clear_baseline_manifest_checkpointed(&mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap();
        assert!(interrupted.is_break());
        assert_eq!(
            engine.store().load_coherent_baseline_manifest().unwrap().unwrap().snapshot_id,
            "replacement"
        );

        engine.set_serves_external_baseline(true).unwrap();
        let fingerprints = (0..=WORKSPACE_APPLY_BATCH_ROWS)
            .map(|index| {
                (
                    FileKey::configuration(format!("File{index}.bsl")),
                    crate::store::PersistedFingerprint {
                        file_size: index as u64,
                        file_mtime_secs: index as i64,
                        file_mtime_nanos: 0,
                        content_fingerprint: format!("content-{index}"),
                        canonical: format!("canonical-{index}"),
                    },
                )
            })
            .collect();
        engine.store().save_overlay_fingerprint_cache("replacement", &fingerprints).unwrap();
        checkpoints = 0;
        let interrupted = engine.set_serves_external_baseline_checkpointed(false, &mut || {
            checkpoints += 1;
            if checkpoints == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(interrupted.is_break());
        assert!(engine.serves_external_baseline);
        assert_eq!(engine.store().overlay_fingerprint_keys().unwrap().len(), fingerprints.len());
    }

    /// Clean initialization only records which baseline the overlay matches; an unreadable
    /// manifest leaves that unknown instead of keeping the resident-fed reindex inert.
    #[test]
    fn a_clean_start_with_an_unreadable_manifest_still_initializes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        let mut engine = SearchEngine::fts_only(&db).unwrap();
        engine.set_workspace_root(dir.path().to_path_buf());
        engine.set_serves_external_baseline(true).unwrap();
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute_batch("ALTER TABLE baseline_manifest RENAME TO hidden_manifest;")
            .unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        assert!(engine.try_workspace_overlay_retry_signals().unwrap().initialized);
        assert_eq!(engine.try_workspace_overlay_baseline_identity(), None);
    }

    /// A local store has no baseline copy beyond its own rows, which the batch deletes: a removed
    /// file is not hidden, and is not counted among deleted baseline files for ever.
    #[test]
    fn a_local_drift_removal_hides_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_workspace_root(dir.path().to_path_buf());
        engine.initialize_workspace_overlay_clean().unwrap();
        let removed = FileKey::configuration("Removed.bsl");
        let chunks = code_chunk::Chunker::chunk("Процедура Тест()\nКонецПроцедуры");
        engine.ingest_fused_file(&removed, b"hash", &chunks, &vec![None; chunks.len()]).unwrap();
        assert!(!engine.serves_external_baseline);
        let outcome = engine.apply_prepared_workspace_drift_batch(
            &[],
            std::slice::from_ref(&removed),
            &[],
            &mut || ControlFlow::Continue(()),
        );
        assert!(matches!(outcome, ControlFlow::Continue(Ok(_))));
        let stats = engine.workspace_overlay_stats_read_only().unwrap().unwrap();
        assert_eq!(stats.deleted_files, 0, "a local removal was counted as a hidden baseline file");
    }

    #[test]
    fn prepared_drift_batch_rolls_back_owner_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let removed = FileKey::configuration("Removed.bsl");
        let context = FileKey::configuration("Context.bsl");
        let chunks = code_chunk::Chunker::chunk("Процедура Тест()\nКонецПроцедуры");
        engine.ingest_fused_file(&removed, b"hash", &chunks, &vec![None; chunks.len()]).unwrap();
        let mut checkpoints = 0;
        let outcome = engine.apply_prepared_workspace_drift_batch(
            &[],
            std::slice::from_ref(&removed),
            std::slice::from_ref(&context),
            &mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        assert!(outcome.is_break());
        assert!(engine.store().file_hash(&removed.root_id, &removed.path).unwrap().is_some());
        assert!(!engine.context_dirty_paths("code").unwrap().contains(&context));
        assert!(engine.workspace_overlay_dirty_paths().unwrap().is_empty());
    }

    /// The seq a slice reports is the one its marks carry, so a consumer bounded by it clears
    /// exactly those marks; a slice without context rows reports none.
    #[test]
    fn a_drift_slice_reports_the_seq_of_the_marks_it_placed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let context = FileKey::configuration("Context.bsl");
        let mut checkpoint = || ControlFlow::Continue(());
        let none = engine.apply_prepared_workspace_drift_batch(&[], &[], &[], &mut checkpoint);
        assert!(matches!(none, ControlFlow::Continue(Ok(None))));
        let placed = match engine.apply_prepared_workspace_drift_batch(
            &[],
            &[],
            std::slice::from_ref(&context),
            &mut checkpoint,
        ) {
            ControlFlow::Continue(Ok(Some(seq))) => seq,
            other => panic!("context rows placed no seq: {other:?}"),
        };
        assert_eq!(placed, engine.mark_seq_handle().load(std::sync::atomic::Ordering::SeqCst));
        assert!(engine.context_dirty_paths("code").unwrap().contains(&context));
        struct NoContext;
        impl crate::ports::GraphContextProvider for NoContext {
            fn graph_context(&self, _: &str, _: &str, _: &str) -> Option<String> {
                None
            }
        }
        engine.refresh_dirty_contexts(&NoContext, placed - 1).unwrap();
        assert!(engine.context_dirty_paths("code").unwrap().contains(&context), "cleared early");
        engine.refresh_dirty_contexts(&NoContext, placed).unwrap();
        assert!(!engine.context_dirty_paths("code").unwrap().contains(&context));
    }

    #[test]
    fn workspace_apply_n_plus_one_rows_use_two_fenced_transactions() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute("CREATE TABLE applied (value INTEGER NOT NULL)", []).unwrap();
        let rows: Vec<usize> = (0..=WORKSPACE_APPLY_BATCH_ROWS).collect();
        let mut admissions = 0;
        let mut apply = |operation: &mut dyn FnMut() -> Result<(), SearchError>| {
            admissions += 1;
            FenceOutcome::Applied(operation())
        };

        for batch in rows.chunks(WORKSPACE_APPLY_BATCH_ROWS) {
            let outcome = SearchEngine::fenced_value(&mut apply, || {
                let transaction = connection.unchecked_transaction()?;
                for value in batch {
                    transaction.execute(
                        "INSERT INTO applied (value) VALUES (?1)",
                        rusqlite::params![*value as i64],
                    )?;
                }
                transaction.commit()?;
                Ok(())
            })
            .unwrap();
            assert!(matches!(outcome, FenceOutcome::Applied(())));
        }

        assert_eq!(admissions, 2);
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM applied", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            (WORKSPACE_APPLY_BATCH_ROWS + 1) as i64
        );
    }

    #[test]
    #[allow(
        clippy::type_complexity,
        reason = "the closure spells the checkpointed apply signature"
    )]
    fn checkpointed_atomic_transaction_rolls_back_at_batch_boundary() {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        connection.execute("CREATE TABLE applied (value INTEGER NOT NULL)", []).unwrap();
        let mut admissions = 0;
        let mut checkpoints = 0;
        let mut apply = |operation: &mut dyn FnMut(
            &mut dyn FnMut() -> ControlFlow<()>,
        )
            -> ControlFlow<(), Result<(), SearchError>>| {
            admissions += 1;
            let mut checkpoint = || {
                checkpoints += 1;
                ControlFlow::Break(())
            };
            match operation(&mut checkpoint) {
                ControlFlow::Break(()) => FenceOutcome::Released,
                ControlFlow::Continue(result) => FenceOutcome::Applied(result),
            }
        };

        let outcome = SearchEngine::fenced_checkpointed_value(&mut apply, |checkpoint| {
            let transaction = connection.unchecked_transaction().unwrap();
            for value in 0..=WORKSPACE_APPLY_BATCH_ROWS {
                transaction
                    .execute(
                        "INSERT INTO applied (value) VALUES (?1)",
                        rusqlite::params![value as i64],
                    )
                    .unwrap();
                if (value + 1) % WORKSPACE_APPLY_BATCH_ROWS == 0 && checkpoint().is_break() {
                    return ControlFlow::Break(());
                }
            }
            transaction.commit().unwrap();
            ControlFlow::Continue(Ok(()))
        })
        .unwrap();

        assert!(matches!(outcome, FenceOutcome::Released));
        assert_eq!(admissions, 1);
        assert_eq!(checkpoints, 1);
        assert_eq!(
            connection
                .query_row("SELECT COUNT(*) FROM applied", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            0,
            "dropping the interrupted transaction rolls back every row"
        );
    }

    #[test]
    fn fused_file_rolls_back_hash_and_all_chunks_at_the_64_chunk_checkpoint() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let key = FileKey::configuration("Module.bsl");
        let old = crate::Chunk {
            kind: code_chunk::ChunkKind::Procedure,
            name: "Старая".to_owned(),
            is_export: true,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "Процедура Старая() Экспорт\nКонецПроцедуры".to_owned(),
        };
        engine.ingest_fused_file(&key, b"old", &[old], &[None]).unwrap();

        let chunks: Vec<_> = (0..=WORKSPACE_APPLY_BATCH_ROWS)
            .map(|index| crate::Chunk {
                kind: code_chunk::ChunkKind::Procedure,
                name: format!("Новая{index}"),
                is_export: true,
                annotations: Vec::new(),
                line_start: index as u32 * 2 + 1,
                line_end: index as u32 * 2 + 2,
                text: format!("Процедура Новая{index}() Экспорт\nКонецПроцедуры"),
            })
            .collect();
        let contexts = vec![None; chunks.len()];
        let mut checkpoints = 0;
        let cancelled =
            engine.ingest_fused_file_checkpointed(&key, b"new", &chunks, &contexts, &mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
        assert!(cancelled.is_break());
        assert_eq!(checkpoints, 2, "initial admission plus the 64-chunk heartbeat");
        assert_eq!(
            engine.store().file_hash(&key.root_id, &key.path).unwrap(),
            Some(b"old".to_vec())
        );
        assert_eq!(engine.chunk_count().unwrap(), 1);
        assert_eq!(engine.text_search("Старая", 10, Some("code")).unwrap().len(), 1);
        assert!(engine.text_search("Новая64", 10, Some("code")).unwrap().is_empty());

        let mut permit = || ControlFlow::Continue(());
        assert!(matches!(
            engine.ingest_fused_file_checkpointed(&key, b"new", &chunks, &contexts, &mut permit,),
            ControlFlow::Continue(Ok(()))
        ));
        assert_eq!(
            engine.store().file_hash(&key.root_id, &key.path).unwrap(),
            Some(b"new".to_vec())
        );
        assert_eq!(engine.chunk_count().unwrap(), WORKSPACE_APPLY_BATCH_ROWS + 1);
        assert!(engine.text_search("Старая", 10, Some("code")).unwrap().is_empty());
        assert_eq!(engine.text_search("Новая64", 10, Some("code")).unwrap().len(), 1);
    }

    #[derive(Default)]
    struct TestCatalog {
        snapshots: HashMap<String, Snapshot>,
    }

    impl SnapshotCatalog for TestCatalog {
        fn resolve_baseline(
            &self,
            baseline: &BaselineRef,
        ) -> Result<Option<Snapshot>, SearchError> {
            let id = baseline.snapshot_id.as_ref().map(|id| id.0.as_str()).unwrap_or_default();
            Ok(self.snapshots.get(id).cloned())
        }
    }

    #[derive(Default)]
    struct TestContentStore {
        documents: HashMap<String, Vec<IndexedDocument>>,
    }

    impl SnapshotContentStore for TestContentStore {
        fn load_snapshot_documents(
            &self,
            snapshot: &Snapshot,
        ) -> Result<Vec<IndexedDocument>, SearchError> {
            Ok(self.documents.get(&snapshot.id.0).cloned().unwrap_or_default())
        }
    }

    #[test]
    fn workspace_constructor_publish_fence() {
        use crate::{
            Chunk, ChunkKind, EmbedderConfig, EmbeddingExecutionPolicy, SearchConfig, Store,
        };
        use std::cell::Cell;

        fn config(dim: usize) -> SearchConfig {
            SearchConfig {
                embedder: EmbedderConfig { dim: Some(dim), ..EmbedderConfig::default() },
                execution: EmbeddingExecutionPolicy::default(),
            }
        }

        fn seed(db_path: &std::path::Path, dim: usize) {
            let mut store = Store::open(db_path).unwrap();
            let chunk = Chunk {
                kind: ChunkKind::Procedure,
                name: "Процедура".to_owned(),
                is_export: true,
                annotations: Vec::new(),
                line_start: 1,
                line_end: 2,
                text: "Процедура Процедура()\nКонецПроцедуры".to_owned(),
            };
            store
                .reindex_file(
                    crate::workspace_roots::CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"hash",
                    &[chunk],
                    Some(&[vec![1.0; dim]]),
                )
                .unwrap();
        }

        fn sibling(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
            let mut value = path.as_os_str().to_os_string();
            value.push(suffix);
            value.into()
        }

        fn prepared_temps(path: &std::path::Path) -> Vec<std::path::PathBuf> {
            let name = path.file_name().unwrap().to_string_lossy();
            std::fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|candidate| {
                    let candidate = candidate.file_name().unwrap().to_string_lossy();
                    candidate.starts_with(name.as_ref()) && candidate.contains(".tmp-")
                })
                .collect()
        }

        #[allow(
            clippy::type_complexity,
            reason = "the closure spells the checkpointed apply signature"
        )]
        fn run_apply(
            apply: &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>,
        ) -> FenceOutcome<Result<(), SearchError>> {
            CONSTRUCTOR_APPLY_ACTIVE.with(|active| {
                assert!(!active.replace(true));
                let mut checkpoint = || ControlFlow::Continue(());
                let result = match apply(&mut checkpoint) {
                    ControlFlow::Continue(result) => result,
                    ControlFlow::Break(()) => unreachable!("permit checkpoint cannot cancel"),
                };
                active.set(false);
                FenceOutcome::Applied(result)
            })
        }

        let dir = stdx::test_temp::tempdir().unwrap();

        // Refusing the first group neither creates nor migrates a store.
        let refused_open = dir.path().join("refused-open.db");
        assert!(matches!(
            SearchEngine::fts_only_fenced(&refused_open, |_| FenceOutcome::TransientRefusal)
                .unwrap(),
            FenceOutcome::TransientRefusal
        ));
        assert!(!refused_open.exists());

        // FTS is its own group in the overlay constructor. The refused rebuild leaves the
        // deliberately emptied FTS table untouched.
        let refused_fts = dir.path().join("refused-fts.db");
        seed(&refused_fts, 8);
        rusqlite::Connection::open(&refused_fts)
            .unwrap()
            .execute("DELETE FROM chunks_fts", [])
            .unwrap();
        let calls = Cell::new(0usize);
        let overlay =
            SearchEngine::semantic_overlay_only_fenced(&refused_fts, config(8), |apply| {
                calls.set(calls.get() + 1);
                if calls.get() == 1 {
                    run_apply(apply)
                } else {
                    FenceOutcome::Superseded
                }
            })
            .unwrap();
        assert!(matches!(overlay, FenceOutcome::Superseded));
        assert_eq!(calls.get(), 2);
        assert_eq!(Store::open_existing(&refused_fts).unwrap().fts_count().unwrap(), 0);

        // A semantic constructor builds HNSW between callbacks. The thread-local assertion in
        // `load_or_build_index_unpublished` proves the build does not run while `run_apply` marks
        // the callback active; refusing the following sidecar group publishes neither artifact.
        let refused_sidecar = dir.path().join("refused-sidecar.db");
        seed(&refused_sidecar, 8);
        let calls = Cell::new(0usize);
        let semantic = SearchEngine::new_fenced(&refused_sidecar, config(8), |apply| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                assert_eq!(prepared_temps(&refused_sidecar).len(), 2);
                FenceOutcome::TransientRefusal
            } else {
                run_apply(apply)
            }
        })
        .unwrap();
        assert!(matches!(semantic, FenceOutcome::TransientRefusal));
        assert_eq!(calls.get(), 2);
        assert!(!sibling(&refused_sidecar, ".usearch").exists());
        assert!(!sibling(&refused_sidecar, ".usearch.json").exists());
        assert!(prepared_temps(&refused_sidecar).is_empty());

        // A database change after prepare is an operation error, not a lease refusal or a stale
        // sidecar publication.
        let changed_baseline = dir.path().join("changed-baseline.db");
        seed(&changed_baseline, 8);
        let calls = Cell::new(0usize);
        let changed = SearchEngine::new_fenced(&changed_baseline, config(8), |apply| {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                assert_eq!(prepared_temps(&changed_baseline).len(), 2);
                rusqlite::Connection::open(&changed_baseline)
                    .unwrap()
                    .execute(
                        "UPDATE meta SET value = CAST(value AS INTEGER) + 1 WHERE key = 'embedding_generation'",
                        [],
                    )
                    .unwrap();
            }
            run_apply(apply)
        });
        assert!(changed.is_err());
        assert!(!sibling(&changed_baseline, ".usearch.json").exists());

        // All three modes admit successfully with the same callback contract.
        assert!(matches!(
            SearchEngine::fts_only_fenced(&dir.path().join("fts.db"), run_apply).unwrap(),
            FenceOutcome::Applied(_)
        ));
        assert!(matches!(
            SearchEngine::semantic_overlay_only_fenced(
                &dir.path().join("overlay.db"),
                config(8),
                run_apply,
            )
            .unwrap(),
            FenceOutcome::Applied(_)
        ));
        assert!(matches!(
            SearchEngine::new_fenced(&dir.path().join("semantic.db"), config(8), run_apply)
                .unwrap(),
            FenceOutcome::Applied(_)
        ));

        // An admitted operation error remains `Err`, never a callback refusal.
        let missing_parent = dir.path().join("missing").join("error.db");
        assert!(SearchEngine::fts_only_fenced(&missing_parent, run_apply).is_err());
    }

    #[test]
    #[allow(
        clippy::type_complexity,
        reason = "the closure spells the checkpointed apply signature"
    )]
    fn embedding_publish_fence() {
        use crate::{
            Chunk, ChunkKind, EmbedderConfig, EmbeddingExecutionPolicy, SearchConfig, Store,
        };
        use std::io::{Read, Write};

        fn server(
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
            max_active: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
        ) -> String {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { continue };
                    let calls = std::sync::Arc::clone(&calls);
                    let active = std::sync::Arc::clone(&active);
                    let max_active = max_active.clone();
                    std::thread::spawn(move || {
                        calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let mut bytes = Vec::new();
                        let mut buffer = [0u8; 2048];
                        loop {
                            let read = stream.read(&mut buffer).unwrap_or(0);
                            if read == 0 {
                                break;
                            }
                            bytes.extend_from_slice(&buffer[..read]);
                            let Some(split) =
                                bytes.windows(4).position(|window| window == b"\r\n\r\n")
                            else {
                                continue;
                            };
                            let headers = String::from_utf8_lossy(&bytes[..split]).to_lowercase();
                            let length = headers
                                .lines()
                                .find_map(|line| line.strip_prefix("content-length:"))
                                .and_then(|value| value.trim().parse::<usize>().ok())
                                .unwrap_or(0);
                            if bytes.len() >= split + 4 + length {
                                break;
                            }
                        }
                        let split =
                            bytes.windows(4).position(|window| window == b"\r\n\r\n").unwrap();
                        let input_count =
                            serde_json::from_slice::<serde_json::Value>(&bytes[split + 4..])
                                .unwrap()["input"]
                                .as_array()
                                .unwrap()
                                .len();
                        if let Some(max_active) = max_active.as_ref() {
                            let now = active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                            max_active.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                            // Answer only once two requests have been in flight together, so
                            // the overlap does not depend on how fast the second one arrives.
                            // A sequential client never gets there: under `timing_contract` it
                            // is answered at the watchdog and the concurrency assertion rejects
                            // it, while an ordinary run waits for the second request and hangs.
                            let give_up = std::time::Instant::now() + HANG_WATCHDOG;
                            while max_active.load(std::sync::atomic::Ordering::SeqCst) < 2
                                && std::time::Instant::now() < give_up
                            {
                                std::thread::yield_now();
                            }
                        }
                        let data: Vec<_> = (0..input_count)
                        .map(|index| serde_json::json!({"index": index, "embedding": [1.0, 0.0, 0.0]}))
                        .collect();
                        let body = serde_json::json!({"data": data}).to_string();
                        write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    )
                    .unwrap();
                        if max_active.is_some() {
                            active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    });
                }
            });
            format!("http://{address}")
        }

        fn seed(path: &Path, files: usize) {
            let mut store = Store::open(path).unwrap();
            for index in 0..files {
                let name = format!("П{index}");
                let chunk = Chunk {
                    kind: ChunkKind::Procedure,
                    name: name.clone(),
                    is_export: false,
                    annotations: Vec::new(),
                    line_start: 1,
                    line_end: 2,
                    text: format!("Процедура {name}()\nКонецПроцедуры"),
                };
                store
                    .reindex_file(
                        CONFIGURATION_ROOT_ID,
                        &format!("M{index}.bsl"),
                        name.as_bytes(),
                        &[chunk],
                        None,
                    )
                    .unwrap();
            }
        }

        fn sidecar(path: &Path) -> PathBuf {
            let mut value = path.as_os_str().to_os_string();
            value.push(".usearch.json");
            value.into()
        }

        fn prepared_temps(path: &Path) -> Vec<PathBuf> {
            let name = path.file_name().unwrap().to_string_lossy();
            let mut paths: Vec<_> = fs::read_dir(path.parent().unwrap())
                .unwrap()
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|candidate| {
                    let candidate = candidate.file_name().unwrap().to_string_lossy();
                    candidate.starts_with(name.as_ref()) && candidate.contains(".tmp-")
                })
                .collect();
            paths.sort();
            paths
        }

        let network_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: server(std::sync::Arc::clone(&network_calls), None),
                model: "test".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: EmbeddingExecutionPolicy {
                batch_size: 2,
                concurrency: 1,
                progress_interval: 1,
            },
        };
        let dir = stdx::test_temp::tempdir().unwrap();

        let created = dir.path().join("created-by-wrapper.db");
        assert!(
            !created.exists()
                && SearchEngine::embed_pending_chunks_standalone(&created, &config, None, None)
                    .unwrap()
                    .is_empty()
                && created.exists(),
            "the direct compatibility wrapper still creates and initializes its database"
        );

        let wrapper = dir.path().join("wrapper.db");
        seed(&wrapper, 2);
        assert_eq!(
            SearchEngine::embed_pending_chunks_standalone(&wrapper, &config, None, None)
                .unwrap()
                .len(),
            2
        );
        assert!(Store::open_existing(&wrapper)
            .unwrap()
            .load_pending_embedding_documents("code")
            .unwrap()
            .is_empty());

        let parallel_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let parallel_config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: server(
                    std::sync::Arc::clone(&parallel_calls),
                    Some(std::sync::Arc::clone(&max_active)),
                ),
                model: "parallel-test".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: EmbeddingExecutionPolicy {
                batch_size: 1,
                concurrency: 2,
                progress_interval: 1,
            },
        };
        let parallel = dir.path().join("parallel-direct.db");
        seed(&parallel, 2);
        SearchEngine::embed_pending_chunks_standalone(&parallel, &parallel_config, None, None)
            .unwrap();
        assert_eq!(parallel_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(
            max_active.load(std::sync::atomic::Ordering::SeqCst) > 1,
            "the direct non-fenced path preserves configured concurrency"
        );

        let stop = || false;
        assert!(matches!(
            SearchEngine::embed_pending_chunks_fenced(
                &wrapper,
                &config,
                None,
                Some(&stop),
                |operation| FenceOutcome::Applied(operation()),
            )
            .unwrap(),
            FenceOutcome::Released
        ));
        assert_eq!(
            SearchEngine::embed_pending_chunks_standalone(&wrapper, &config, None, Some(&stop),)
                .unwrap()
                .len(),
            2,
            "the direct wrapper preserves its partial-index return contract on stop"
        );

        let preflight_refused = dir.path().join("preflight-refused.db");
        seed(&preflight_refused, 2);
        let before = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        assert!(matches!(
            SearchEngine::embed_pending_chunks_fenced(
                &preflight_refused,
                &config,
                None,
                None,
                |_| FenceOutcome::TransientRefusal,
            )
            .unwrap(),
            FenceOutcome::TransientRefusal
        ));
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "a refused fresh collection preflight performs no network call"
        );

        let refused_batch = dir.path().join("refused-batch.db");
        seed(&refused_batch, 4);
        let mut calls = 0;
        // The progress flag outlives its status line: a broker backend stays alive while it
        // is raised, so a refused batch has to lower it again. `raised` is the positive
        // control — without it "lowered afterwards" would hold on a flag nobody ever raised.
        let progress = IndexProgress::new();
        let mut raised = false;
        let result = SearchEngine::embed_pending_chunks_fenced(
            &refused_batch,
            &config,
            Some(&progress),
            None,
            |operation| {
                calls += 1;
                raised |= progress.is_active();
                if calls == 1 {
                    FenceOutcome::Applied(operation())
                } else {
                    FenceOutcome::TransientRefusal
                }
            },
        )
        .unwrap();
        assert!(matches!(result, FenceOutcome::TransientRefusal));
        assert_eq!(calls, 2);
        assert!(raised, "the pass never marked itself active; the check below proves nothing");
        assert!(!progress.is_active(), "a refused batch left the pass marked active");
        assert_eq!(
            Store::open_existing(&refused_batch)
                .unwrap()
                .load_pending_embedding_documents("code")
                .unwrap()
                .len(),
            4,
            "the paid batch remains pending when its first commit is refused"
        );

        let retried_batch = dir.path().join("retried-batch.db");
        seed(&retried_batch, 2);
        let before = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        let mut admissions = 0;
        let mut retries = 0;
        let result = SearchEngine::embed_pending_chunks_fenced_retrying(
            &retried_batch,
            &config,
            None,
            None,
            |operation| {
                admissions += 1;
                if admissions == 2 {
                    FenceOutcome::TransientRefusal
                } else {
                    FenceOutcome::Applied(operation())
                }
            },
            || {
                retries += 1;
                true
            },
        )
        .unwrap();
        assert!(matches!(result, FenceOutcome::Applied(_)));
        assert_eq!(retries, 1);
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst) - before,
            1,
            "retrying a refused SQLite commit must not repeat its paid network batch"
        );

        let retried_sidecar = dir.path().join("retried-sidecar.db");
        seed(&retried_sidecar, 2);
        let before = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        let mut admissions = 0;
        let mut retries = 0;
        let mut refused_temps = Vec::new();
        let result = SearchEngine::embed_pending_chunks_fenced_retrying(
            &retried_sidecar,
            &config,
            None,
            None,
            |operation| {
                admissions += 1;
                if admissions == 3 {
                    refused_temps = prepared_temps(&retried_sidecar);
                    assert_eq!(refused_temps.len(), 2);
                    FenceOutcome::TransientRefusal
                } else {
                    if admissions == 4 {
                        assert_eq!(prepared_temps(&retried_sidecar), refused_temps);
                    }
                    FenceOutcome::Applied(operation())
                }
            },
            || {
                retries += 1;
                true
            },
        )
        .unwrap();
        assert!(matches!(result, FenceOutcome::Applied(_)));
        assert_eq!(retries, 1);
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst) - before,
            1,
            "retrying the prepared final bundle must not repeat network work"
        );
        assert!(sidecar(&retried_sidecar).exists());
        assert!(prepared_temps(&retried_sidecar).is_empty());

        let refused_sidecar = dir.path().join("refused-sidecar.db");
        seed(&refused_sidecar, 4);
        let mut calls = 0;
        let result = SearchEngine::embed_pending_chunks_fenced(
            &refused_sidecar,
            &config,
            None,
            None,
            |operation| {
                calls += 1;
                if calls < 5 {
                    FenceOutcome::Applied(operation())
                } else {
                    FenceOutcome::Superseded
                }
            },
        )
        .unwrap();
        assert!(matches!(result, FenceOutcome::Superseded));
        assert_eq!(calls, 5);
        assert!(Store::open_existing(&refused_sidecar)
            .unwrap()
            .load_pending_embedding_documents("code")
            .unwrap()
            .is_empty());
        assert!(!sidecar(&refused_sidecar).exists());

        let refused_overlay = dir.path().join("refused-overlay");
        fs::create_dir(&refused_overlay).unwrap();
        fs::write(refused_overlay.join("Changed.bsl"), "Процедура Измененная()\nКонецПроцедуры")
            .unwrap();
        let overlay_db = refused_overlay.join("search.db");
        Store::open(&overlay_db)
            .unwrap()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "baseline".to_owned(),
                snapshot_fingerprint: None,
                files: Vec::new(),
            })
            .unwrap();
        let roots = crate::WorkspaceRoots::build(&refused_overlay, &refused_overlay, &[]).0;
        let before = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        let planned = SearchEngine::plan_workspace_overlay_standalone(
            &overlay_db,
            Some(config.embedder.clone()),
            &roots,
            true,
            BaselineHashMode::NormalizedChunks,
            std::collections::HashMap::new(),
            None,
            &std::collections::HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst),
            before,
            "Phase A plans the overlay without a single network call"
        );
        let (plan, cached_vectors, semantic_failure) = planned.into_parts();
        assert!(semantic_failure.is_none());
        assert!(cached_vectors.is_empty(), "nothing is paid for yet");
        let missing = plan.missing_embeddings().clone();
        assert!(!missing.is_empty());

        let before = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        let mut admissions = 0;
        let mut retries = 0;
        let embedded = SearchEngine::embed_workspace_overlay_standalone(
            &overlay_db,
            config.embedder.clone(),
            &missing,
            &|| true,
            |operation| {
                admissions += 1;
                if admissions == 2 {
                    FenceOutcome::TransientRefusal
                } else {
                    FenceOutcome::Applied(operation())
                }
            },
            &mut || {
                retries += 1;
                true
            },
            |_| Ok(()),
        )
        .unwrap();
        let FenceOutcome::Applied(embedded) = embedded else {
            panic!("the retained overlay batch must commit on retry")
        };
        assert_eq!(retries, 1);
        assert_eq!(embedded, missing.len());
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst) - before,
            1,
            "retrying the refused overlay cache commit retains its paid batch"
        );
        let embeddings = Store::open_existing(&overlay_db)
            .unwrap()
            .load_overlay_embedding_cache("test", 3)
            .unwrap();
        assert_eq!(embeddings.len(), missing.len(), "every paid vector survived the retry");

        let mut overlay_engine = SearchEngine::fts_only(&overlay_db).unwrap();
        overlay_engine.initialize_workspace_roots(roots).unwrap();
        overlay_engine.set_serves_external_baseline(true).unwrap();
        let baseline = overlay_engine.workspace_overlay_publication_baseline().unwrap();
        let mut staged = overlay_engine
            .stage_workspace_overlay_publication(plan, embeddings, &baseline)
            .unwrap();
        let after_phase_b = network_calls.load(std::sync::atomic::Ordering::SeqCst);
        let mut refuse_once = true;
        let mut publish =
            |operation: &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>| {
                if std::mem::take(&mut refuse_once) {
                    FenceOutcome::TransientRefusal
                } else {
                    SearchEngine::permit_checkpointed_apply(operation)
                }
            };
        assert!(matches!(
            SearchEngine::fenced_checkpointed_value(&mut publish, |checkpoint| {
                overlay_engine.apply_staged_workspace_overlay_publication(&mut staged, checkpoint)
            })
            .unwrap(),
            FenceOutcome::TransientRefusal
        ));
        assert!(matches!(
            SearchEngine::fenced_checkpointed_value(&mut publish, |checkpoint| {
                overlay_engine.apply_staged_workspace_overlay_publication(&mut staged, checkpoint)
            })
            .unwrap(),
            FenceOutcome::Applied(super::PublishOutcome::Applied { .. })
        ));
        assert_eq!(
            network_calls.load(std::sync::atomic::Ordering::SeqCst),
            after_phase_b,
            "retrying the staged Phase C bundle performs no network call"
        );
    }

    #[test]
    fn local_overlay_prime_uses_file_hash_and_reuses_exact_base_vectors() {
        use crate::{EmbedderConfig, EmbeddingExecutionPolicy, Store};
        use std::io::{Read, Write};

        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let submitted_inputs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server_calls = std::sync::Arc::clone(&calls);
        let server_inputs = std::sync::Arc::clone(&submitted_inputs);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let server_calls = std::sync::Arc::clone(&server_calls);
                let server_inputs = std::sync::Arc::clone(&server_inputs);
                std::thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let mut buffer = [0u8; 2048];
                    loop {
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        if read == 0 {
                            break;
                        }
                        bytes.extend_from_slice(&buffer[..read]);
                        let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n")
                        else {
                            continue;
                        };
                        let headers = String::from_utf8_lossy(&bytes[..split]).to_lowercase();
                        let length = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .and_then(|value| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if bytes.len() >= split + 4 + length {
                            let input_count = serde_json::from_slice::<serde_json::Value>(
                                &bytes[split + 4..split + 4 + length],
                            )
                            .unwrap()["input"]
                                .as_array()
                                .unwrap()
                                .len();
                            server_inputs
                                .fetch_add(input_count, std::sync::atomic::Ordering::SeqCst);
                            server_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let data: Vec<_> = (0..input_count)
                                .map(|index| {
                                    serde_json::json!({"index": index, "embedding": [1.0, 0.0, 0.0]})
                                })
                                .collect();
                            let body = serde_json::json!({"data": data}).to_string();
                            write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                            .unwrap();
                            break;
                        }
                    }
                });
            }
        });

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("search.db");
        let file_path = workspace.join("Module.bsl");
        let unchanged_path = workspace.join("Unchanged.bsl");
        let before =
            "Процедура Стабильная()\nКонецПроцедуры\nПроцедура Измененная()\nКонецПроцедуры";
        let after =
            "Процедура Стабильная()\nКонецПроцедуры\nПроцедура Измененная2()\nКонецПроцедуры";
        let unchanged = "Процедура ДругойФайл()\nКонецПроцедуры";
        fs::write(&file_path, before).unwrap();
        fs::write(&unchanged_path, unchanged).unwrap();

        let mut store = Store::open(&db_path).unwrap();
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                blake3::hash(before.as_bytes()).as_bytes(),
                &code_chunk::Chunker::chunk(before),
                None,
            )
            .unwrap();
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "Unchanged.bsl",
                blake3::hash(unchanged.as_bytes()).as_bytes(),
                &code_chunk::Chunker::chunk(unchanged),
                None,
            )
            .unwrap();
        drop(store);

        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: format!("http://{address}"),
                model: "test".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: EmbeddingExecutionPolicy::default(),
        };
        SearchEngine::embed_pending_chunks_standalone(&db_path, &config, None, None).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // A stale remote manifest remains in SQLite across a mode switch. Local priming must
        // compare raw file hashes and may reuse exact base payloads regardless of that manifest.
        Store::open_existing(&db_path)
            .unwrap()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "retained-remote-snapshot".to_owned(),
                snapshot_fingerprint: Some("retained-fingerprint".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    collection: "code".to_owned(),
                    root_id: CONFIGURATION_ROOT_ID.to_owned(),
                    path: "Module.bsl".to_owned(),
                    file_fingerprint: "stale-remote-file-fingerprint".to_owned(),
                    document_count: 2,
                    file_object_id: "retained-object".to_owned(),
                }],
            })
            .unwrap();
        fs::write(&file_path, after).unwrap();
        let roots = WorkspaceRoots::build(workspace, workspace, &[]).0;
        let before_prime = calls.load(std::sync::atomic::Ordering::SeqCst);
        let inputs_before_prime = submitted_inputs.load(std::sync::atomic::Ordering::SeqCst);
        let planned = SearchEngine::plan_workspace_overlay_standalone(
            &db_path,
            Some(config.embedder.clone()),
            &roots,
            false,
            BaselineHashMode::RawFileBytes,
            HashMap::new(),
            None,
            &HashSet::new(),
        )
        .unwrap();
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst) - before_prime,
            0,
            "Phase A sends nothing"
        );
        let (plan, cached_vectors, semantic_failure) = planned.into_parts();
        assert!(semantic_failure.is_none());
        let missing = plan.missing_embeddings().clone();
        assert_eq!(plan.overlay_file_count(), 1);
        assert_eq!(missing.len(), 1);
        assert_eq!(plan.reused_embeddings().len(), 1);
        assert_eq!(cached_vectors.len(), 1, "the hydrated baseline vector is a paid one");
        let embedded = SearchEngine::embed_workspace_overlay_standalone(
            &db_path,
            config.embedder.clone(),
            &missing,
            &|| true,
            |operation| FenceOutcome::Applied(operation()),
            &mut || false,
            |_| Ok(()),
        )
        .unwrap();
        let FenceOutcome::Applied(embedded) = embedded else {
            panic!("the local overlay batch should be admitted")
        };
        assert_eq!(embedded, 1);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst) - before_prime,
            1,
            "the changed semantic payload should be sent in one HTTP batch"
        );
        assert_eq!(
            submitted_inputs.load(std::sync::atomic::Ordering::SeqCst) - inputs_before_prime,
            1,
            "exactly the changed semantic payload should be sent to the provider"
        );
    }

    #[test]
    fn standalone_overlay_merges_disk_vectors_into_a_partial_live_cache() {
        use crate::{Embedder, EmbedderConfig, Store};

        // A bound-then-dropped listener leaves an address that refuses connections, so any
        // embedding request fails the prime with a transport error instead of passing silently.
        let unreachable = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let embedder_config = EmbedderConfig {
            base_url: format!("http://{unreachable}"),
            model: "test".to_owned(),
            dim: Some(3),
            api_key: None,
            provider: None,
            ..Default::default()
        };

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        fs::write(
            dir.path().join("Module.bsl"),
            "Процедура Первая()\n    Сообщить(1);\nКонецПроцедуры\n\
             Процедура Вторая()\n    Сообщить(2);\nКонецПроцедуры",
        )
        .unwrap();
        let store = Store::open(&db_path).unwrap();
        store
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "baseline".to_owned(),
                snapshot_fingerprint: None,
                files: Vec::new(),
            })
            .unwrap();
        let roots = WorkspaceRoots::build(dir.path(), dir.path(), &[]).0;

        let embedder = Embedder::new(embedder_config.clone());
        let mut keys: Vec<String> = SearchEngine::plan_workspace_overlay_standalone(
            &db_path,
            Some(embedder_config.clone()),
            &roots,
            true,
            BaselineHashMode::NormalizedChunks,
            HashMap::new(),
            None,
            &HashSet::new(),
        )
        .unwrap()
        .plan()
        .missing_embeddings()
        .keys()
        .cloned()
        .collect();
        keys.sort();
        assert!(keys.len() >= 2, "the fixture must plan at least two distinct inputs: {keys:?}");

        let on_disk: HashMap<String, Vec<f32>> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| (key.clone(), vec![index as f32 + 1.0, 0.0, 0.0]))
            .collect();
        store.save_overlay_embedding_cache(embedder.model_id(), embedder.dim(), &on_disk).unwrap();
        drop(store);

        // Phase A is network-free: the only thing that differs between these calls is which
        // paid vectors it finds.
        let try_plan = |live: HashMap<String, Vec<f32>>| {
            SearchEngine::plan_workspace_overlay_standalone(
                &db_path,
                Some(embedder_config.clone()),
                &roots,
                true,
                BaselineHashMode::NormalizedChunks,
                live,
                None,
                &HashSet::new(),
            )
        };
        let prime = |live: HashMap<String, Vec<f32>>| {
            let planned = try_plan(live)
                .expect("every planned input is on disk, so no embedding request may be sent");
            assert!(planned.plan().missing_embeddings().is_empty());
            planned.cached_vectors
        };

        // An unrelated key in memory must not hide the exact keys saved on disk.
        let stray = "stray".to_owned();
        let embeddings = prime(HashMap::from([(stray.clone(), vec![9.0, 9.0, 9.0])]));
        for key in &keys {
            assert_eq!(embeddings.get(key), on_disk.get(key), "disk vector for {key}");
        }
        assert!(!embeddings.contains_key(&stray));

        // A key held in both caches keeps the in-memory value; the other still comes from disk.
        let live_value = vec![7.0, 7.0, 7.0];
        let embeddings = prime(HashMap::from([(keys[0].clone(), live_value.clone())]));
        assert_eq!(embeddings.get(&keys[0]), Some(&live_value));
        for key in &keys[1..] {
            assert_eq!(embeddings.get(key), on_disk.get(key), "disk vector for {key}");
        }

        // A disk row whose vector length disagrees with the embedder dimension is no hit: the
        // input stays owed to Phase B instead of counting as a paid vector.
        let store = Store::open_existing(&db_path).unwrap();
        store
            .save_overlay_embedding_cache(
                embedder.model_id(),
                embedder.dim(),
                &HashMap::from([(keys[1].clone(), vec![0.25, 0.75])]),
            )
            .unwrap();
        drop(store);
        let planned =
            try_plan(HashMap::from([(stray, vec![9.0, 9.0, 9.0])])).expect("Phase A never embeds");
        assert!(!planned.cached_vectors.contains_key(&keys[1]));
        assert!(planned.plan().missing_embeddings().contains_key(&keys[1]));
    }

    /// Every chunk row of a store, in id order: what a boot ingest writes, including the
    /// order it writes it in.
    fn chunk_rows(db_path: &Path) -> Vec<(i64, String, String, String, u32, u32, String)> {
        let connection = rusqlite::Connection::open(db_path).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT c.id, f.path, c.kind, c.symbol_name, c.line_start, c.line_end, c.text
                 FROM chunks c JOIN files f ON f.id = c.file_id ORDER BY c.id",
            )
            .unwrap();
        statement
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    }

    #[test]
    fn boot_ingest_drafted_in_windows_writes_the_rows_of_the_sequential_ingest() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        // Sizes across the window's byte cap: the big module closes a window on its own,
        // the small ones share windows, and one file is unreadable as source.
        let big = (0..40)
            .map(|i| format!("Процедура Большая{i}()\n    Х = {i};\nКонецПроцедуры\n"))
            .collect::<String>();
        let modules = [
            ("Alpha.bsl", "Процедура Альфа()\nКонецПроцедуры\n".to_owned()),
            ("Beta.bsl", "Функция Бета()\n    Возврат 1;\nКонецФункции\n".to_owned()),
            ("Gamma.bsl", big),
            ("Delta.bsl", "// только комментарий\n".to_owned()),
            ("Epsilon.bsl", "Процедура Эпсилон()\nКонецПроцедуры\n".to_owned()),
        ];
        for (name, text) in &modules {
            fs::write(workspace.join(name), text).unwrap();
        }
        fs::write(workspace.join("Broken.bsl"), [0xff, 0xfe, 0x00]).unwrap();

        let windowed_db = workspace.join("windowed.db");
        let mut windowed = SearchEngine::fts_only(&windowed_db).unwrap();
        let files = windowed.boot_ingest_files(workspace);
        assert_eq!(files.len(), 6, "every module and the unreadable file are walked");
        let window = stdx::batch::BatchBudget::files(2).with_bytes(600);
        let ingested = match windowed
            .ingest_boot_files_fenced_by(
                &files,
                false,
                window,
                &mut SearchEngine::permit_checkpointed_apply,
            )
            .unwrap()
        {
            FenceOutcome::Applied(result) => result,
            other => panic!("the permit-all fence applied nothing: {other:?}"),
        };
        assert_eq!((ingested.indexed, ingested.unread), (4, 1));

        let sequential_db = workspace.join("sequential.db");
        let mut sequential = SearchEngine::fts_only(&sequential_db).unwrap();
        let reference = sequential.ingest_files_fts(&files).unwrap();
        assert_eq!((reference.indexed, reference.unread), (4, 1));

        let rows = chunk_rows(&windowed_db);
        assert_eq!(rows.len(), 43, "forty big procedures and three small modules");
        assert_eq!(rows, chunk_rows(&sequential_db));

        // A warm store: every readable file's hash is the stored one, so nothing is written
        // and the rows stay as they were, ids included.
        let again = match windowed
            .ingest_boot_files_fenced_by(
                &files,
                false,
                window,
                &mut SearchEngine::permit_checkpointed_apply,
            )
            .unwrap()
        {
            FenceOutcome::Applied(result) => result,
            other => panic!("the permit-all fence applied nothing: {other:?}"),
        };
        assert_eq!((again.indexed, again.unread), (0, 1));
        assert_eq!(rows, chunk_rows(&windowed_db));

        // The comparison sees the write order: the same files ingested backwards land
        // under other ids, so an ingest that reordered its windows could not pass above.
        let reversed_db = workspace.join("reversed.db");
        let mut reversed = SearchEngine::fts_only(&reversed_db).unwrap();
        let backwards: Vec<_> = files.iter().rev().cloned().collect();
        reversed
            .ingest_boot_files_fenced_by(
                &backwards,
                false,
                window,
                &mut SearchEngine::permit_checkpointed_apply,
            )
            .unwrap();
        assert_ne!(rows, chunk_rows(&reversed_db));
    }

    /// The drafting pool parses a file only when its hash is not the one the store
    /// holds: an unchanged file comes back read and hashed but unparsed, a changed or
    /// new one with its chunks, a file cut by an embedder's policy unparsed whatever its
    /// hash, and a file that is not UTF-8 as its read error.
    #[test]
    fn a_draft_parses_only_a_changed_file_under_the_plain_chunker() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("Module.bsl");
        let text = "Процедура Черновик()\nКонецПроцедуры\n";
        fs::write(&path, text).unwrap();
        let hash = blake3::hash(text.as_bytes());

        let read = |draft: super::DraftedBootFile| match draft {
            super::DraftedBootFile::Read { content, hash: drafted, chunks } => {
                assert_eq!(content, text);
                assert_eq!(drafted, hash);
                chunks
            }
            super::DraftedBootFile::Unread(error) => panic!("the file reads: {error}"),
        };
        let unchanged =
            read(SearchEngine::draft_boot_file(&path, true, Some(&hash.as_bytes()[..])));
        assert!(unchanged.is_none(), "an unchanged file is not parsed");

        let other = blake3::hash(b"an earlier version");
        for stored in [Some(&other.as_bytes()[..]), None] {
            let chunks = read(SearchEngine::draft_boot_file(&path, true, stored))
                .expect("a changed or new file is parsed on the pool");
            assert_eq!(chunks.len(), 1);
            assert_eq!(chunks[0].kind, ChunkKind::Procedure);
            assert_eq!(chunks[0].name, "Черновик");
        }

        let cut_by_the_embedder = read(SearchEngine::draft_boot_file(&path, false, None));
        assert!(cut_by_the_embedder.is_none(), "the embedder's cut stays on the store's thread");

        fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();
        assert!(matches!(
            SearchEngine::draft_boot_file(&path, true, None),
            super::DraftedBootFile::Unread(_)
        ));
    }

    #[test]
    fn text_search_sees_workspace_overlay_without_reindex() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура СтараяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        fs::write(&file, "Процедура НоваяПроцедура()\nКонецПроцедуры").unwrap();

        // The warmup (Embed) builds the overlay; interactive queries (ReuseOnly) never cold-scan.
        engine.prime_workspace_overlay().unwrap();

        let hits = engine.text_search("НоваяПроцедура", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbol_name, "НоваяПроцедура");
    }

    #[test]
    fn index_directory_deferred_preserves_graph_context_without_embedding() {
        struct StubProvider;
        impl crate::ports::GraphContextProvider for StubProvider {
            fn graph_context(
                &self,
                _rel_path: &str,
                symbol_name: &str,
                _kind: &str,
            ) -> Option<String> {
                Some(format!("calls: {symbol_name}_helper"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура Тест()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_graph_context_provider(std::sync::Arc::new(StubProvider));

        let indexed = engine.index_directory_deferred(workspace).unwrap();
        assert_eq!(indexed, 1);

        // Chunks are written with graph context but no vectors yet — the deferred
        // background pass embeds the stored, already-enriched text.
        assert_eq!(engine.vector_count(), 0);
        let pending = engine.store().load_pending_embedding_documents("code").unwrap();
        let method = pending
            .iter()
            .find(|(_, doc)| doc.symbol_name == "Тест")
            .expect("method chunk should be pending embedding");
        assert_eq!(method.1.graph_context.as_deref(), Some("calls: Тест_helper"));
    }

    /// A context the provider failed to render is indexed as owed, not as "no context": the
    /// file is marked for the next context refresh and the provider's owner is told the mark.
    #[test]
    fn index_directory_deferred_owes_a_context_the_provider_failed_to_render() {
        use std::sync::atomic::{AtomicI64, Ordering};

        #[derive(Default)]
        struct Unreadable {
            owed: AtomicI64,
        }
        impl crate::ports::GraphContextProvider for Unreadable {
            fn graph_context(&self, _: &str, _: &str, _: &str) -> Option<String> {
                None
            }
            fn try_graph_context(
                &self,
                _: &str,
                _: &str,
                _: &str,
            ) -> Result<Option<String>, crate::GraphContextError> {
                Err(crate::GraphContextError("graph unavailable".to_owned()))
            }
            fn context_marks_owed(&self, mark_high: i64) {
                self.owed.fetch_max(mark_high, Ordering::SeqCst);
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура Тест()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        let provider = std::sync::Arc::new(Unreadable::default());
        engine.set_graph_context_provider(provider.clone());

        assert_eq!(engine.index_directory_deferred(workspace).unwrap(), 1, "the file is indexed");
        let key = FileKey::configuration("CommonModule.bsl");
        assert!(
            engine.context_dirty_paths("code").unwrap().contains(&key),
            "the file owes the render it could not get"
        );
        let owed = provider.owed.load(Ordering::SeqCst);
        assert!(owed > 0, "the provider's owner is told which mark is owed");
        assert_eq!(
            engine.store().context_dirty_paths_bounded("code", owed).unwrap().len(),
            1,
            "the reported mark covers the file"
        );
    }

    #[test]
    fn text_search_hides_deleted_baseline_file() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура УдаляемаяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        fs::remove_file(&file).unwrap();

        // The warmup (Embed) builds the overlay; interactive queries (ReuseOnly) never cold-scan.
        engine.prime_workspace_overlay().unwrap();

        let hits = engine.text_search("УдаляемаяПроцедура", 10, Some("code")).unwrap();
        assert!(hits.is_empty());
    }

    /// A clean start knows of the files that were not read, takes an empty module for the read
    /// file it is, finds the text of a repaired file at the first refresh after the edit, and
    /// drops old unread keys when a later clean pass reads the repaired file.
    #[test]
    fn a_clean_start_keeps_the_unread_files_until_they_are_read() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let files = [("Plain.bsl", &b"\n"[..]), ("Empty.bsl", b""), ("Old.bsl", b"\xd4\xf3")];
        for (name, bytes) in files {
            fs::write(workspace.join(name), bytes).unwrap();
        }
        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        let FenceOutcome::Applied(ingest) = engine
            .index_directory_fts_fenced(workspace, SearchEngine::permit_checkpointed_apply)
            .unwrap()
        else {
            panic!("permit-all ingest fence must apply");
        };
        assert_eq!(ingest.unread, 1);
        engine.initialize_workspace_overlay_clean_with_unread(ingest.unread_keys).unwrap();

        let owed = engine.workspace_overlay_debt().unwrap();
        assert_eq!((owed.initialized, owed.pending, owed.unread), (true, 0, 1));

        let old = workspace.join("Old.bsl");
        fs::write(&old, "Процедура Починенная()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&old).unwrap());
        assert_eq!(engine.text_search("Починенная", 10, Some("code")).unwrap().len(), 1);
        assert_eq!(engine.workspace_overlay_debt().unwrap().unread, 0);

        // Repeat a clean pass after a file becomes unreadable and is repaired without a watcher
        // mark: a subsequent clean init replaces the old unread set rather than carrying it over.
        fs::write(&old, b"\xd4\xf3").unwrap();
        let FenceOutcome::Applied(unreadable) = engine
            .index_directory_fts_fenced(workspace, SearchEngine::permit_checkpointed_apply)
            .unwrap()
        else {
            panic!("permit-all ingest fence must apply");
        };
        assert_eq!(unreadable.unread, 1, "an unreadable edit over an indexed file is still caught");
        engine.initialize_workspace_overlay_clean_with_unread(unreadable.unread_keys).unwrap();
        assert_eq!(engine.workspace_overlay_debt().unwrap().unread, 1);

        fs::write(&old, "Процедура СноваЧистая()\nКонецПроцедуры").unwrap();
        let FenceOutcome::Applied(repaired) = engine
            .index_directory_fts_fenced(workspace, SearchEngine::permit_checkpointed_apply)
            .unwrap()
        else {
            panic!("permit-all ingest fence must apply");
        };
        assert_eq!(repaired.unread, 0);
        engine.initialize_workspace_overlay_clean_with_unread(repaired.unread_keys).unwrap();
        assert_eq!(engine.workspace_overlay_debt().unwrap().unread, 0);
    }

    /// The debt of an overlay that has never been built is not zero, and the counts cannot say
    /// so: they answer for marks the overlay could serve, and an uninitialized one serves none.
    /// A reader that took the counts alone would call such an answer complete — permanently so
    /// in a profile whose overlay is never built at all.
    #[test]
    fn an_uninitialized_overlay_owes_what_its_counts_cannot_say() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура СтараяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();

        fs::write(&file, "Процедура НоваяПроцедура()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());

        let owed = engine.workspace_overlay_debt().unwrap();
        assert!(!owed.initialized, "no pass has built this overlay yet");
        assert_eq!(
            owed.pending, 0,
            "the count an uninitialized overlay reports is the same zero a caught-up one \
             reports — which is why `initialized` has to be a fact of its own"
        );
        assert_eq!(owed.unread, 0);

        engine.prime_workspace_overlay().unwrap();

        let owed = engine.workspace_overlay_debt().unwrap();
        assert!(owed.initialized, "the priming pass built the overlay");
        assert_eq!(owed.pending, 0, "the pass answered the mark it was given");

        fs::write(&file, "Процедура ТретьяПроцедура()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        let owed = engine.workspace_overlay_debt().unwrap();
        assert!(owed.initialized);
        assert_eq!(owed.pending, 1, "an initialized overlay counts what it still owes");
    }

    #[test]
    fn workspace_overlay_stats_report_changed_files() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура СтараяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        fs::write(&file, "Процедура НоваяПроцедура()\nКонецПроцедуры").unwrap();

        // The warmup (Embed) builds the overlay; `search status` (ReuseOnly) never cold-scans.
        engine.prime_workspace_overlay().unwrap();

        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 1);
        assert_eq!(stats.deleted_files, 0);
        assert_eq!(stats.hidden_paths, 1);
        assert_eq!(stats.lexical_chunks, 1);
    }

    #[test]
    fn resolved_workspace_view_combines_local_baseline_with_overlay() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let changed = workspace.join("ChangedModule.bsl");
        let stable = workspace.join("StableModule.bsl");
        fs::write(&changed, "Процедура СтараяПроцедура()\nКонецПроцедуры").unwrap();
        fs::write(&stable, "Процедура СтабильнаяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        fs::write(&changed, "Процедура НоваяПроцедура()\nКонецПроцедуры").unwrap();

        // The warmup (Embed) builds the overlay; the resolved view reads it via ReuseOnly.
        engine.prime_workspace_overlay().unwrap();

        let view = engine.resolve_workspace_code_view().unwrap().unwrap();
        let symbols: HashSet<&str> =
            view.documents().iter().map(|document| document.symbol_name.as_str()).collect();

        assert!(symbols.contains("НоваяПроцедура"));
        assert!(symbols.contains("СтабильнаяПроцедура"));
        assert!(!symbols.contains("СтараяПроцедура"));
    }

    #[test]
    fn resolved_workspace_view_can_target_explicit_baseline_snapshot() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let changed = workspace.join("ChangedModule.bsl");
        fs::write(&changed, "Процедура ЛокальнаяВерсия()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);

        fs::write(&changed, "Процедура OverlayВерсия()\nКонецПроцедуры").unwrap();

        // The warmup (Embed) builds the overlay; the resolved view reads it via ReuseOnly.
        engine.prime_workspace_overlay().unwrap();

        let baseline = BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "external-main");
        let snapshot = Snapshot::new("external-main", CorpusId::WorkspaceCode);
        let mut catalog = TestCatalog::default();
        catalog.snapshots.insert(snapshot.id.0.clone(), snapshot.clone());

        let mut content_store = TestContentStore::default();
        content_store.documents.insert(
            snapshot.id.0.clone(),
            vec![
                IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "ChangedModule.bsl".to_owned(),
                    symbol_name: "БазоваяВерсия".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 1,
                    line_end: 2,
                    text: "базовая".to_owned(),
                    content_hash: "base-changed".to_owned(),
                    graph_context: None,
                    source_span: None,
                },
                IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "StableModule.bsl".to_owned(),
                    symbol_name: "СтабильноИзBaseline".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 1,
                    line_end: 2,
                    text: "stable".to_owned(),
                    content_hash: "base-stable".to_owned(),
                    graph_context: None,
                    source_span: None,
                },
            ],
        );

        let view = engine
            .resolve_workspace_code_view_with(baseline, catalog, content_store)
            .unwrap()
            .unwrap();
        let symbols: HashSet<&str> =
            view.documents().iter().map(|document| document.symbol_name.as_str()).collect();

        assert!(symbols.contains("OverlayВерсия"));
        assert!(symbols.contains("СтабильноИзBaseline"));
        assert!(!symbols.contains("БазоваяВерсия"));
    }

    #[test]
    fn workspace_overlay_stats_use_persisted_manifest_without_hiding_unchanged_files() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура БазоваяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-1".to_owned(),
                snapshot_fingerprint: Some("fp-1".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "CommonModule.bsl".to_owned(),
                    file_fingerprint: crate::workspace_overlay::fingerprint_content(
                        "Процедура БазоваяПроцедура()\nКонецПроцедуры",
                        "CommonModule.bsl",
                    ),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();

        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 0);
        assert_eq!(stats.deleted_files, 0);
        assert_eq!(stats.hidden_paths, 0);
    }

    #[test]
    fn workspace_overlay_lexical_hits_use_persisted_manifest_for_modified_file() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура ЛокальнаяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-1".to_owned(),
                snapshot_fingerprint: Some("fp-1".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "CommonModule.bsl".to_owned(),
                    file_fingerprint: "different-fingerprint".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();

        // The warmup (Embed) builds the overlay; interactive queries (ReuseOnly) never cold-scan.
        engine.prime_workspace_overlay().unwrap();

        let (hits, hidden_paths) =
            engine.workspace_overlay_lexical_hits("ЛокальнаяПроцедура", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbol_name, "ЛокальнаяПроцедура");
        assert!(hidden_paths.contains(&FileKey::configuration("CommonModule.bsl")));
    }

    #[test]
    fn watcher_mode_applies_dirty_file_updates() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура СтараяПроцедура()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        // The warmup (Embed) initializes the overlay; afterwards the watcher's dirty-path marks are
        // applied incrementally on the next ReuseOnly query without any cold full-tree scan.
        engine.prime_workspace_overlay().unwrap();

        let initial = engine.workspace_overlay_stats().unwrap().unwrap();
        assert!(initial.watcher_mode);
        assert_eq!(initial.overlay_files, 0);

        fs::write(&file, "Процедура ОбновленаЧерезWatcher()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());

        let hits = engine.text_search("ОбновленаЧерезWatcher", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].symbol_name, "ОбновленаЧерезWatcher");
    }

    /// A dirty mark is not a feeder: on a store nothing feeds, marking a path must not flip the
    /// overlay into watcher mode. The mode doubles as "skip the full rescan", so a mark alone
    /// would stop the corpus from ever following the disk (github#186).
    #[test]
    fn a_dirty_mark_alone_does_not_enable_watcher_mode() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.initialize_workspace_roots(roots).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();

        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        assert!(
            engine
                .workspace_overlay_dirty_paths()
                .unwrap()
                .contains(&FileKey::configuration("A.bsl")),
            "the mark itself is recorded",
        );
        assert!(
            !engine.workspace_overlay_stats().unwrap().unwrap().watcher_mode,
            "a mark is not a feeder and must not skip the full rescan",
        );
    }

    /// The same rule for a removal: it records its mark and its hiding, but the mode stays off
    /// until a feeder asks for it — the boot reconcile removes before any sink exists, and
    /// flipping the mode there would leave a hub-less daemon following nothing (github#186).
    #[test]
    fn a_removal_alone_does_not_enable_watcher_mode() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.initialize_workspace_roots(roots).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        engine.store().upsert_file(crate::CONFIGURATION_ROOT_ID, "A.bsl", b"h", "code").unwrap();

        fs::remove_file(&file).unwrap();
        assert!(engine.remove_workspace_path(&file).unwrap());
        assert!(
            !engine.workspace_overlay_stats().unwrap().unwrap().watcher_mode,
            "a removal is not a feeder either",
        );
    }

    #[test]
    fn search_with_embedding_uses_precomputed_vector_without_network() {
        use crate::embedder::EmbedderConfig;
        use crate::{Chunk, ChunkKind, Store};

        // Populate a file-backed store with two chunks carrying distinct stored vectors, so the
        // engine builds a real vector index from them. The embedder points at an unreachable URL:
        // the embedding-free search paths must never call it, so the query resolves offline.
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");

        let chunk = |name: &str| Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec![],
            line_start: 0,
            line_end: 1,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        };
        let vec_a = vec![1.0f32, 0.0, 0.0];
        let vec_b = vec![0.0f32, 1.0, 0.0];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "a.bsl",
                    b"ha",
                    &[chunk("Альфа")],
                    Some(std::slice::from_ref(&vec_a)),
                )
                .unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "b.bsl",
                    b"hb",
                    &[chunk("Бета")],
                    Some(std::slice::from_ref(&vec_b)),
                )
                .unwrap();
        }

        let config = crate::SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: crate::EmbeddingExecutionPolicy::default(),
        };
        let engine = SearchEngine::new(&db_path, config).unwrap();

        // Querying with chunk A's own vector ranks A first; with B's vector, B first. This
        // exercises `search_with_embedding` -> `search_persisted_with_embedding` (the batched
        // `chunks_by_ids` lookup) end to end with no embed round-trip.
        let hits_a = engine.search_with_embedding(&vec_a, 5, None).unwrap();
        assert_eq!(hits_a.first().map(|h| h.symbol_name.as_str()), Some("Альфа"));

        let hits_b = engine.search_with_embedding(&vec_b, 5, None).unwrap();
        assert_eq!(hits_b.first().map(|h| h.symbol_name.as_str()), Some("Бета"));
    }

    #[test]
    fn cancelled_overlay_phase_c_rolls_back_and_retries_the_same_bundle() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let mut manifest = HashMap::new();
        let mut manifest_files = Vec::new();
        for index in 0..=WORKSPACE_APPLY_BATCH_ROWS {
            let path = format!("M{index}.bsl");
            fs::write(
                workspace.join(&path),
                format!("Процедура Локальная{index}()\nКонецПроцедуры"),
            )
            .unwrap();
            let key = FileKey::configuration(&path);
            manifest.insert(key, "remote-version".to_owned());
            manifest_files.push(crate::BaselineManifestFile {
                root_id: CONFIGURATION_ROOT_ID.to_owned(),
                collection: "code".to_owned(),
                path,
                file_fingerprint: "remote-version".to_owned(),
                document_count: 1,
                file_object_id: format!("object-{index}"),
            });
        }
        let mut engine = SearchEngine::fts_only(&workspace.join("search.db")).unwrap();
        let roots = crate::WorkspaceRoots::build(workspace, workspace, &[]).0;
        engine.initialize_workspace_roots(roots.clone()).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fingerprint".to_owned()),
                files: manifest_files,
            })
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        let baseline = engine.workspace_overlay_publication_baseline().unwrap();
        let plan =
            crate::workspace_overlay::WorkspaceOverlayCache::plan_full_refresh_from_manifest(
                &manifest,
                &roots,
                engine.store(),
                &HashMap::new(),
                None,
                baseline.distrusted(),
            )
            .unwrap();
        let cache_before = engine.workspace_overlay_stats().unwrap();
        let mut prepared =
            engine.stage_workspace_overlay_publication(plan, HashMap::new(), &baseline).unwrap();

        let mut checkpoints = 0;
        assert!(engine
            .apply_staged_workspace_overlay_publication(&mut prepared, &mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break());
        assert_eq!(checkpoints, 2);
        assert_eq!(engine.workspace_overlay_stats().unwrap(), cache_before);
        assert!(engine
            .store()
            .load_overlay_fingerprint_cache("snap")
            .unwrap()
            .unwrap_or_default()
            .is_empty());

        let mut permit = || ControlFlow::Continue(());
        assert!(matches!(
            engine.apply_staged_workspace_overlay_publication(&mut prepared, &mut permit),
            ControlFlow::Continue(Ok(super::PublishOutcome::Applied { overlay_files, .. }))
                if overlay_files == WORKSPACE_APPLY_BATCH_ROWS + 1
        ));
        assert_eq!(
            engine.store().load_overlay_fingerprint_cache("snap").unwrap().unwrap().len(),
            WORKSPACE_APPLY_BATCH_ROWS + 1
        );
    }

    #[test]
    fn interactive_overlay_semantic_does_not_embed_overlay_chunks_when_vectors_absent() {
        use crate::embedder::EmbedderConfig;
        use std::time::{Duration, Instant};

        // An overlay engine wired to an unreachable embedder. The interactive overlay refresh is
        // ReuseOnly: with no cached vectors it must NOT embed the changed file's chunks inline
        // (that would hit the dead embedder and stall the lock-held query). The overlay still
        // refreshes lexically, and the call returns promptly rather than blocking on an embed.
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура ЛокальнаяПравка()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let config = crate::SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: crate::EmbeddingExecutionPolicy::default(),
        };
        let mut engine = SearchEngine::semantic_overlay_only(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-1".to_owned(),
                snapshot_fingerprint: Some("fp-1".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "CommonModule.bsl".to_owned(),
                    file_fingerprint: "different-fingerprint".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();

        // Populate the overlay lexically the way the lock-free warmup does — plan the refresh and
        // publish it with NO embeddings (the embed step failed against the dead endpoint). This is
        // the exact failed-semantic-warmup state the fix targets: the overlay carries lexical docs
        // but no vectors, and interactive queries must answer from it without ever cold-scanning or
        // embedding inline.
        let manifest =
            engine.store().load_baseline_manifest_fingerprints("code").unwrap().unwrap_or_default();
        let plan =
            crate::workspace_overlay::WorkspaceOverlayCache::plan_full_refresh_from_manifest(
                &manifest,
                &crate::WorkspaceRoots::build(workspace, workspace, &[]).0,
                engine.store(),
                &std::collections::HashMap::new(),
                None,
                &std::collections::HashSet::new(),
            )
            .unwrap();
        engine
            .publish_workspace_overlay(
                plan,
                std::collections::HashMap::new(),
                &engine.workspace_overlay_publication_baseline().unwrap(),
            )
            .unwrap();

        // Lexical overlay still sees the change without any embedding round-trip.
        let (lexical, _hidden) =
            engine.workspace_overlay_lexical_hits("ЛокальнаяПравка", 10).unwrap();
        assert_eq!(lexical.len(), 1);

        // The semantic overlay query embeds only the QUERY (fast connection-refused on a dead
        // endpoint), never the overlay chunks. Either way it returns quickly; it must not stall
        // trying to embed the uncached chunk. The result is allowed to be an error (query embed
        // failed), but it must come back fast.
        let started = Instant::now();
        let _ = engine.workspace_overlay_semantic_hits("ЛокальнаяПравка", 10);
        if cfg!(timing_contract) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "ReuseOnly query must not block on inline overlay embedding"
            );
        }
    }

    /// The consumer for the context-dirty marks: `refresh_dirty_contexts` re-renders each
    /// dirty file's chunks against the provider, rewrites only those whose context
    /// changed (clearing their embedding so the embed machinery re-embeds), leaves
    /// unchanged ones alone, and clears every processed mark. Without this consumer the
    /// marks are write-only and `.xml` edits re-render nothing.
    #[test]
    fn refresh_dirty_contexts_rerenders_changed_context_and_clears_marks() {
        use crate::{Chunk, ChunkKind, Store};

        struct Stub;
        impl crate::ports::GraphContextProvider for Stub {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                match symbol_name {
                    "Изменённая" => Some("новый контекст".to_owned()),
                    "Стабильная" => Some("тот же контекст".to_owned()),
                    _ => None,
                }
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        let chunk = |name: &str| Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec![],
            line_start: 0,
            line_end: 1,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        };
        let vec = vec![1.0f32, 0.0, 0.0];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file_with_context(
                    CONFIGURATION_ROOT_ID,
                    "Owned.bsl",
                    b"h1",
                    &[chunk("Изменённая")],
                    Some(std::slice::from_ref(&vec)),
                    Some(&[Some("старый контекст".to_owned())]),
                )
                .unwrap();
            store
                .reindex_file_with_context(
                    CONFIGURATION_ROOT_ID,
                    "Stable.bsl",
                    b"h2",
                    &[chunk("Стабильная")],
                    Some(std::slice::from_ref(&vec)),
                    Some(&[Some("тот же контекст".to_owned())]),
                )
                .unwrap();
        }

        let engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Stable.bsl").unwrap();
        let gen_before = engine.store().embedding_generation().unwrap();

        let stats = engine.refresh_dirty_contexts(&Stub, i64::MAX).unwrap();
        assert_eq!(stats.paths_cleared, 2, "both marked paths are processed");
        assert_eq!(stats.chunks_updated, 1, "only the file whose context changed is rewritten");
        assert_eq!(stats.cleared_embeddings, 1, "the one rewritten chunk had its embedding NULLed");

        // Every mark is cleared.
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());

        // The changed context is rewritten; the stable one is untouched.
        let docs = engine.store().load_indexed_documents(Some("code")).unwrap();
        let changed = docs.iter().find(|d| d.symbol_name == "Изменённая").unwrap();
        assert_eq!(changed.graph_context.as_deref(), Some("новый контекст"));
        let stable = docs.iter().find(|d| d.symbol_name == "Стабильная").unwrap();
        assert_eq!(stable.graph_context.as_deref(), Some("тот же контекст"));

        // Only the changed chunk had its embedding cleared (→ pending re-embed), which
        // bumped the vector generation; the stable chunk kept its vector.
        assert!(engine.store().embedding_generation().unwrap() > gen_before);
        let pending = engine.store().load_pending_embedding_documents("code").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1.symbol_name, "Изменённая");
    }

    #[test]
    fn context_pending_tracks_remaining_marks_not_historical_sequence() {
        struct NoContext;
        impl crate::ports::GraphContextProvider for NoContext {
            fn graph_context(&self, _rel: &str, _symbol_name: &str, _kind: &str) -> Option<String> {
                None
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let first_seq =
            engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "M.bsl").unwrap();
        let (_, outcome) = engine
            .refresh_dirty_contexts_fenced(&NoContext, first_seq, false, &mut |operation| {
                let mut checkpoint = || ControlFlow::Continue(());
                match operation(&mut checkpoint) {
                    ControlFlow::Break(()) => FenceOutcome::Released,
                    ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                }
            })
            .unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());
        assert!(!engine.semantic_index_qualification().context_pending);

        // A no-op refresh below the historical allocator high-water must not resurrect
        // debt after the only row has already been consumed.
        let (_, outcome) = engine
            .refresh_dirty_contexts_fenced(&NoContext, 0, false, &mut |operation| {
                let mut checkpoint = || ControlFlow::Continue(());
                match operation(&mut checkpoint) {
                    ControlFlow::Break(()) => FenceOutcome::Released,
                    ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                }
            })
            .unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        assert!(engine.store().mark_seq_handle().load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert!(!engine.semantic_index_qualification().context_pending);

        // A genuinely newer mark remains pending when this pass's fence cannot consume it.
        let newer_seq =
            engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "N.bsl").unwrap();
        let (_, outcome) = engine
            .refresh_dirty_contexts_fenced(&NoContext, newer_seq - 1, false, &mut |operation| {
                let mut checkpoint = || ControlFlow::Continue(());
                match operation(&mut checkpoint) {
                    ControlFlow::Break(()) => FenceOutcome::Released,
                    ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                }
            })
            .unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        assert!(engine.semantic_index_qualification().context_pending);

        let (_, outcome) = engine
            .refresh_dirty_contexts_fenced(&NoContext, newer_seq, false, &mut |operation| {
                let mut checkpoint = || ControlFlow::Continue(());
                match operation(&mut checkpoint) {
                    ControlFlow::Break(()) => FenceOutcome::Released,
                    ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                }
            })
            .unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        assert!(!engine.semantic_index_qualification().context_pending);
    }

    #[test]
    fn dirty_context_refresh_forwards_one_source_snapshot_to_each_method() {
        struct SourceGraph {
            seen: std::sync::Mutex<Vec<(FileKey, String)>>,
            fail_on: Option<&'static str>,
            rewrite_after_first: Option<(PathBuf, String)>,
        }

        impl crate::ports::GraphContextProvider for SourceGraph {
            fn graph_context(&self, _rel: &str, _symbol: &str, _kind: &str) -> Option<String> {
                Some("legacy context".to_owned())
            }

            fn try_graph_context_with_source(
                &self,
                key: &FileKey,
                symbol: &str,
                _kind: &str,
                source: &str,
            ) -> Result<Option<String>, crate::GraphContextError> {
                let mut seen = self.seen.lock().unwrap();
                let first_call = seen.is_empty();
                seen.push((key.clone(), source.to_owned()));
                drop(seen);
                if first_call {
                    if let Some((path, replacement)) = &self.rewrite_after_first {
                        fs::write(path, replacement).unwrap();
                    }
                }
                if self.fail_on == Some(symbol) {
                    return Err(crate::GraphContextError("graph read failed".to_owned()));
                }
                Ok(Some(if self.fail_on.is_some() {
                    format!("unpublished context: {symbol}")
                } else {
                    format!("fresh context: {symbol}")
                }))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let source = "Процедура Первый()\nКонецПроцедуры\nПроцедура Второй()\nКонецПроцедуры";
        fs::write(workspace.join("M.bsl"), source).unwrap();
        let key = FileKey::configuration("M.bsl");
        let chunks = code_chunk::Chunker::chunk(source);
        assert_eq!(chunks.len(), 2);
        {
            let mut store = Store::open(&workspace.join("search.db")).unwrap();
            let old_contexts = vec![Some("old context".to_owned()); chunks.len()];
            store
                .reindex_file_with_context(
                    &key.root_id,
                    &key.path,
                    b"source-snapshot",
                    &chunks,
                    None,
                    Some(&old_contexts),
                )
                .unwrap();
        }

        let mut engine = SearchEngine::fts_only(&workspace.join("search.db")).unwrap();
        engine.set_workspace_root(workspace);
        let provider = SourceGraph {
            seen: std::sync::Mutex::new(Vec::new()),
            fail_on: None,
            rewrite_after_first: Some((
                workspace.join("M.bsl"),
                "Процедура Другая()\nКонецПроцедуры".to_owned(),
            )),
        };
        let seq = engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();
        let stats = engine.refresh_dirty_contexts(&provider, seq).unwrap();
        assert_eq!(stats.paths_cleared, 1);
        let seen = provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the provider should receive each method context once");
        assert!(seen
            .iter()
            .all(|(seen_key, seen_source)| { seen_key == &key && seen_source == source }));
        drop(seen);
        fs::write(workspace.join("M.bsl"), source).unwrap();
        let documents = engine.store().load_indexed_documents(Some("code")).unwrap();
        assert!(documents.iter().all(|document| {
            document.graph_context.as_deref()
                == Some(format!("fresh context: {}", document.symbol_name).as_str())
        }));

        let next_seq = engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();
        let failing = SourceGraph {
            seen: std::sync::Mutex::new(Vec::new()),
            fail_on: Some("Второй"),
            rewrite_after_first: None,
        };
        let stats = engine.refresh_dirty_contexts(&failing, next_seq).unwrap();
        assert_eq!(stats.paths_cleared, 0, "a partial render must not consume the path mark");
        assert!(engine.context_dirty_paths("code").unwrap().contains(&key));
        let after_error = engine.store().load_indexed_documents(Some("code")).unwrap();
        assert_eq!(after_error.len(), documents.len());
        assert!(after_error.iter().all(|document| {
            document.graph_context.as_deref()
                == Some(format!("fresh context: {}", document.symbol_name).as_str())
        }));
    }

    /// github#234: a file the STORE holds no chunks for carries its graph context in its overlay
    /// record alone — created after boot, published by the point path, never committed to
    /// `files`/`chunks`. Re-rendering "the file's chunks" therefore finds nothing to rewrite, and
    /// clearing the context mark there would leave the record serving the previous graph's
    /// context with nothing left to rebuild it: the mark would be consumed by the one carrier
    /// that cannot answer it. The obligation moves to the record's OWN dirty mark, whose
    /// executor — the point refresh — rebuilds the record from the provider the cache now holds.
    #[test]
    fn a_context_mark_the_store_cannot_serve_moves_to_the_overlay_record() {
        struct OldGraph;
        impl crate::ports::GraphContextProvider for OldGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: server | сервер\nSignature: {symbol_name}\n"))
            }
        }
        struct NewGraph;
        impl crate::ports::GraphContextProvider for NewGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: client | клиент\nSignature: {symbol_name}\n"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        fs::write(&file, "Процедура Локальная()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.initialize_workspace_overlay_clean().unwrap();
        engine.set_graph_context_provider(std::sync::Arc::new(OldGraph));
        // After the provider: installing one reopens the overlay (its entries must rebuild
        // against the new source), while the cold-init entry point is what marks it primed.
        engine.initialize_workspace_overlay_clean().unwrap();

        let key = FileKey::configuration("CommonModule.bsl");
        engine.mark_workspace_key_dirty(key.clone()).unwrap();
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();

        // The premise of the whole case: the file's chunks live in the record, not in the store,
        // so nothing in the store-side render below can re-render them.
        assert!(
            engine
                .store()
                .chunks_with_context_for_file("code", &key.root_id, &key.path)
                .unwrap()
                .is_empty(),
            "the store must hold no chunks for this key for the case to mean anything",
        );
        let record_context = |engine: &SearchEngine| {
            engine
                .workspace_overlay_snapshot()
                .unwrap()
                .lexical_documents
                .iter()
                .find(|document| document.symbol_name == "Локальная")
                .and_then(|document| document.graph_context.clone())
        };
        let old = "Dispatch: server | сервер\nSignature: Локальная\n";
        let new = "Dispatch: client | клиент\nSignature: Локальная\n";
        // Positive control: the record carries the context of the graph it was built from.
        assert_eq!(record_context(&engine).as_deref(), Some(old));

        // A publication swaps the provider — exactly what `replace_published_graph_context_provider`
        // does — and the key is context-dirty, as a topology change or an `.xml` drift leaves it.
        engine.replace_published_graph_context_provider(std::sync::Arc::new(NewGraph)).unwrap();
        engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();

        let stats = engine.refresh_dirty_contexts(&NewGraph, i64::MAX).unwrap();
        assert_eq!(stats.paths_transferred, 1, "the key's obligation moved to its record");
        assert_eq!(stats.paths_cleared, 1, "and the context mark is consumed in the same pass");
        assert_eq!(stats.chunks_updated, 0, "the store had nothing to rewrite");
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());
        assert!(
            engine.workspace_overlay_dirty_paths().unwrap().contains(&key),
            "the record owns the obligation now, so the point path will answer it",
        );
        // Nothing rebuilt the record in this pass: it still serves the previous graph's context,
        // which is precisely why the obligation had to survive.
        assert_eq!(record_context(&engine).as_deref(), Some(old));

        // The executor the mark was left for: a point refresh rebuilds the record from the
        // provider the cache holds now.
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();
        assert_eq!(record_context(&engine).as_deref(), Some(new));
        assert!(
            engine.workspace_overlay_dirty_paths().unwrap().is_empty(),
            "the rebuilt record settles its mark",
        );
    }

    /// The ORDER the obligation moves in: the record's dirty mark is placed while the context mark
    /// is still standing, and only then is the context mark cleared — in the same pass, but by a
    /// later statement. A fence that REFUSES the write therefore leaves the key owned by BOTH
    /// carriers; the reverse order, which this test forbids, would leave it owned by neither: the
    /// mark cleared and the record with no obligation to rebuild it.
    #[test]
    #[allow(clippy::type_complexity, reason = "the fence adapter's type is the host's own")]
    fn a_refused_context_refresh_hands_the_store_less_key_over_before_it_clears_the_mark() {
        struct Graph;
        impl crate::ports::GraphContextProvider for Graph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Signature: {symbol_name}\n"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("CommonModule.bsl"), "Процедура Локальная()\nКонецПроцедуры")
            .unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.set_graph_context_provider(std::sync::Arc::new(Graph));
        engine.initialize_workspace_overlay_clean().unwrap();

        let key = FileKey::configuration("CommonModule.bsl");
        engine.mark_workspace_key_dirty(key.clone()).unwrap();
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();
        assert!(
            engine
                .store()
                .chunks_with_context_for_file("code", &key.root_id, &key.path)
                .unwrap()
                .is_empty(),
            "the store must hold no chunks for this key for the case to mean anything",
        );
        engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();

        let mut refuse = |_operation: &mut dyn FnMut(
            &mut dyn FnMut() -> ControlFlow<()>,
        ) -> ControlFlow<
            (),
            Result<(), SearchError>,
        >| FenceOutcome::TransientRefusal;
        let (stats, outcome) =
            engine.refresh_dirty_contexts_fenced(&Graph, i64::MAX, false, &mut refuse).unwrap();
        assert!(matches!(outcome, FenceOutcome::TransientRefusal));
        assert_eq!(stats.paths_transferred, 1, "the obligation was handed over");
        assert_eq!(stats.paths_cleared, 0, "and the refused write cleared no mark");
        assert!(
            engine.context_dirty_paths("code").unwrap().contains(&key),
            "the refused clear leaves the context mark standing",
        );
        assert!(
            engine.workspace_overlay_dirty_paths().unwrap().contains(&key),
            "so the record owes the rebuild as well — the key is never left unowned",
        );
    }

    /// github#234, the GENERAL case: a file the store holds as its BASE version, locally edited —
    /// so the overlay record hides those store rows and serves the key. Re-rendering only the
    /// store rows left the record on the previous graph's context with no obligation left to
    /// rebuild it. One refresh must answer BOTH carriers, while a key with neither rows nor a
    /// record clears exactly as before.
    #[test]
    fn a_context_mark_on_a_key_both_carriers_hold_reaches_the_record_too() {
        struct OldGraph;
        impl crate::ports::GraphContextProvider for OldGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: server | сервер\nSignature: {symbol_name}\n"))
            }
        }
        struct NewGraph;
        impl crate::ports::GraphContextProvider for NewGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: client | клиент\nSignature: {symbol_name}\n"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let base = "Процедура Локальная()\nКонецПроцедуры";
        let edited = "Процедура Локальная()\n    Возврат;\nКонецПроцедуры";
        fs::write(workspace.join("Edited.bsl"), base).unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        // The store carries the BASE version of the file the record will hide. Indexed BEFORE the
        // other file exists, so the second key stays one the store has never held.
        engine.index_directory_fts(workspace).unwrap();
        engine.enable_workspace_watcher_mode();
        engine.set_graph_context_provider(std::sync::Arc::new(OldGraph));
        engine.initialize_workspace_overlay_clean().unwrap();

        // The local edit, and a file the store never saw: the record is what serves the first.
        fs::write(workspace.join("Edited.bsl"), edited).unwrap();
        fs::write(workspace.join("Loose.bsl"), "Процедура Никому()\nКонецПроцедуры").unwrap();
        let edited_key = FileKey::configuration("Edited.bsl");
        let loose_key = FileKey::configuration("Loose.bsl");
        engine.mark_workspace_key_dirty(edited_key.clone()).unwrap();
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();

        assert!(
            !engine
                .store()
                .chunks_with_context_for_file("code", &edited_key.root_id, &edited_key.path)
                .unwrap()
                .is_empty(),
            "the store still carries its base version of the edited file",
        );
        let record_context = |engine: &SearchEngine| {
            engine
                .workspace_overlay_snapshot()
                .unwrap()
                .lexical_documents
                .into_iter()
                .find(|document| document.symbol_name == "Локальная")
                .and_then(|document| document.graph_context)
        };
        let old = "Dispatch: server | сервер\nSignature: Локальная\n";
        let new = "Dispatch: client | клиент\nSignature: Локальная\n";
        // Positive control: the record — not the store — is what serves this key, on the old graph.
        assert_eq!(record_context(&engine).as_deref(), Some(old));

        // A publication swaps the provider; the graph change marks both the edited key and a key
        // with neither store rows nor a record.
        engine.replace_published_graph_context_provider(std::sync::Arc::new(NewGraph)).unwrap();
        engine.store().mark_context_dirty("code", &edited_key.root_id, &edited_key.path).unwrap();
        engine.store().mark_context_dirty("code", &loose_key.root_id, &loose_key.path).unwrap();

        let stats = engine.refresh_dirty_contexts(&NewGraph, i64::MAX).unwrap();
        assert_eq!(
            stats.paths_transferred, 1,
            "the record that hides the rows owes its own rebuild"
        );
        assert!(stats.chunks_updated > 0, "and the hidden store rows are re-rendered as before");
        assert_eq!(stats.paths_cleared, 2, "both context marks are consumed");
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());
        // The store rows now carry the new graph's context …
        let stored: Vec<_> = engine
            .store()
            .chunks_with_context_for_file("code", &edited_key.root_id, &edited_key.path)
            .unwrap()
            .into_iter()
            .map(|row| row.3)
            .collect();
        assert!(
            stored.iter().any(|context| context.as_deref() == Some(new)),
            "the store-side render still happens: {stored:?}",
        );
        // … while the record waits for its executor, still on the old context.
        assert_eq!(record_context(&engine).as_deref(), Some(old));
        let dirty = engine.workspace_overlay_dirty_paths().unwrap();
        assert!(dirty.contains(&edited_key), "the record owns the rebuild");
        assert!(
            !dirty.contains(&loose_key),
            "a key with neither rows nor a record has nothing to rebuild: it clears as before",
        );

        crate::point_refresh::point_refresh_for_test(&engine).unwrap();
        assert_eq!(record_context(&engine).as_deref(), Some(new));
        assert!(engine.workspace_overlay_dirty_paths().unwrap().is_empty());
    }

    /// A token-claim profile routes EVERY key through its token branch, where a key whose disk
    /// version is not the store's is refused a store reindex. That refusal used to keep the context
    /// mark for good on a key served by its overlay record — neither cleared nor answered. The
    /// obligation now moves to the record; a key with no record keeps the mark exactly as before,
    /// because a store-side pass is what has to answer it.
    ///
    /// The policy is built in-test (the same shape the boot builds), so nothing here is gated on
    /// an environment-provided tokenizer.
    #[test]
    fn a_token_claim_hands_overlay_served_keys_to_their_records() {
        struct OldGraph;
        impl crate::ports::GraphContextProvider for OldGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: server | сервер\nSignature: {symbol_name}\n"))
            }
        }
        struct NewGraph;
        impl crate::ports::GraphContextProvider for NewGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: client | клиент\nSignature: {symbol_name}\n"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let tokenizer = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#;
        let tokenizer_path = workspace.join("tokenizer.json");
        fs::write(&tokenizer_path, tokenizer).unwrap();
        let tokenizer_hash = {
            use sha2::Digest;
            sha2::Sha256::digest(tokenizer)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let token_policy = crate::TokenPolicy::load(&tokenizer_path, &tokenizer_hash, 32).unwrap();

        let base = "Процедура Считанная()\nКонецПроцедуры";
        let edited = "Процедура Считанная()\n    Возврат;\nКонецПроцедуры";
        fs::write(workspace.join("Base.bsl"), base).unwrap();
        fs::write(workspace.join("Stable.bsl"), "Процедура Стабильная()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let config = crate::SearchConfig {
            embedder: crate::EmbedderConfig {
                dim: Some(3),
                base_url: "http://127.0.0.1:0".into(),
                token_policy: Some(token_policy),
                ..crate::EmbedderConfig::default()
            },
            ..crate::SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        // The store holds Base.bsl's BASE version and Stable.bsl exactly as it is on disk.
        engine.index_directory_fts(workspace).unwrap();
        engine.enable_workspace_watcher_mode();
        engine.set_graph_context_provider(std::sync::Arc::new(OldGraph));
        engine.initialize_workspace_overlay_clean().unwrap();

        // Two overlay-served keys (one the store never held, one it holds as its base version), a
        // store-side key whose disk version still matches, and a key with no record at all.
        fs::write(workspace.join("New.bsl"), "Процедура Новая()\nКонецПроцедуры").unwrap();
        fs::write(workspace.join("Base.bsl"), edited).unwrap();
        fs::write(workspace.join("Loose.bsl"), "Процедура Никому()\nКонецПроцедуры").unwrap();
        let new_key = FileKey::configuration("New.bsl");
        let base_key = FileKey::configuration("Base.bsl");
        let stable_key = FileKey::configuration("Stable.bsl");
        let loose_key = FileKey::configuration("Loose.bsl");
        for key in [new_key.clone(), base_key.clone()] {
            engine.mark_workspace_key_dirty(key).unwrap();
        }
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();

        let record_context = |engine: &SearchEngine, symbol: &str| {
            engine
                .workspace_overlay_snapshot()
                .unwrap()
                .lexical_documents
                .into_iter()
                .find(|document| document.symbol_name == symbol)
                .and_then(|document| document.graph_context)
        };
        let old = "Dispatch: server | сервер\n";
        let new = "Dispatch: client | клиент\n";
        let old_of = |context: Option<String>| context.expect("a rendered context");
        assert!(old_of(record_context(&engine, "Новая")).contains(old));
        assert!(old_of(record_context(&engine, "Считанная")).contains(old));
        // The premise for the store-visible key: its record hides a base version on disk.
        assert!(
            !engine
                .store()
                .chunks_with_context_for_file("code", &base_key.root_id, &base_key.path)
                .unwrap()
                .is_empty(),
            "the store carries the base version of the edited file",
        );

        engine.replace_published_graph_context_provider(std::sync::Arc::new(NewGraph)).unwrap();
        for key in [&new_key, &base_key, &stable_key, &loose_key] {
            engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();
        }
        let stats = engine.refresh_dirty_contexts(&NewGraph, i64::MAX).unwrap();
        assert_eq!(
            stats.paths_transferred, 2,
            "both records took the obligation the token fence cannot answer",
        );
        assert_eq!(
            stats.paths_cleared, 3,
            "the two transferred keys and the store-side one are cleared",
        );
        assert_eq!(
            engine.context_dirty_paths("code").unwrap(),
            std::collections::HashSet::from([loose_key.clone()]),
            "the key with no record keeps its mark, exactly as before",
        );

        // The store-side key was reindexed in place, with the new context.
        let stable: Vec<_> = engine
            .store()
            .chunks_with_context_for_file("code", &stable_key.root_id, &stable_key.path)
            .unwrap()
            .into_iter()
            .map(|row| row.3)
            .collect();
        assert!(
            stable.iter().any(|context| context.as_deref().is_some_and(|c| c.contains(new))),
            "the token replacement still renders the store's own copy: {stable:?}",
        );

        // The records wait for their executor, then serve the new graph's context.
        let dirty = engine.workspace_overlay_dirty_paths().unwrap();
        assert!(dirty.contains(&new_key) && dirty.contains(&base_key), "{dirty:?}");
        assert!(!dirty.contains(&loose_key), "the kept mark is not a record obligation");
        assert!(old_of(record_context(&engine, "Новая")).contains(old));
        assert!(old_of(record_context(&engine, "Считанная")).contains(old));

        crate::point_refresh::point_refresh_for_test(&engine).unwrap();
        assert!(old_of(record_context(&engine, "Новая")).contains(new));
        assert!(old_of(record_context(&engine, "Считанная")).contains(new));
        assert!(engine.workspace_overlay_dirty_paths().unwrap().is_empty());
    }

    /// github#234 + K1: the token branch's SUCCESS path. The store's copy already matches the disk
    /// (a fused ingest caught up with the edit), so nothing is refused — the pass reindexes the
    /// store's copy and clears the store's mark. The record that serves that key is a SEPARATE
    /// carrier and must still be handed its own obligation, or it keeps serving the previous
    /// graph's context with nothing left to rebuild it. This is the case the mismatch branch never
    /// sees, and the reason the carrier decision is taken once, before either outcome.
    #[test]
    fn a_token_claim_hands_a_synchronized_key_to_its_record_too() {
        struct OldGraph;
        impl crate::ports::GraphContextProvider for OldGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: server | сервер\nSignature: {symbol_name}\n"))
            }
        }
        struct NewGraph;
        impl crate::ports::GraphContextProvider for NewGraph {
            fn graph_context(&self, _rel: &str, symbol_name: &str, _kind: &str) -> Option<String> {
                Some(format!("Dispatch: client | клиент\nSignature: {symbol_name}\n"))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let tokenizer = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#;
        let tokenizer_path = workspace.join("tokenizer.json");
        fs::write(&tokenizer_path, tokenizer).unwrap();
        let tokenizer_hash = {
            use sha2::Digest;
            sha2::Sha256::digest(tokenizer)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
        let token_policy = crate::TokenPolicy::load(&tokenizer_path, &tokenizer_hash, 32).unwrap();

        let base = "Процедура Считанная()\nКонецПроцедуры";
        let edited = "Процедура Считанная()\n    Возврат;\nКонецПроцедуры";
        let file = workspace.join("Base.bsl");
        fs::write(&file, base).unwrap();

        let db_path = workspace.join("bsl-search.db");
        let config = crate::SearchConfig {
            embedder: crate::EmbedderConfig {
                dim: Some(3),
                base_url: "http://127.0.0.1:0".into(),
                token_policy: Some(token_policy),
                ..crate::EmbedderConfig::default()
            },
            ..crate::SearchConfig::default()
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        engine.index_directory_fts(workspace).unwrap();
        engine.enable_workspace_watcher_mode();
        engine.set_graph_context_provider(std::sync::Arc::new(OldGraph));
        engine.initialize_workspace_overlay_clean().unwrap();

        // A local edit the store does not know yet, so the point path builds the record that
        // serves the key from here on.
        fs::write(&file, edited).unwrap();
        let key = FileKey::configuration("Base.bsl");
        engine.mark_workspace_key_dirty(key.clone()).unwrap();
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();

        let record_context = |engine: &SearchEngine| {
            engine
                .workspace_overlay_snapshot()
                .unwrap()
                .lexical_documents
                .into_iter()
                .find(|document| document.symbol_name == "Считанная")
                .and_then(|document| document.graph_context)
        };
        let old = "Dispatch: server | сервер\n";
        let new = "Dispatch: client | клиент\n";
        let old_context = record_context(&engine).expect("the point path built the record");
        assert!(old_context.contains(old), "{old_context}");

        // The fused ingest catches up with the edit: the store's copy IS the disk's now, and the
        // record — which hides that copy — is still the one that serves the key.
        engine.index_directory_fts(workspace).unwrap();
        let disk_hash = blake3::hash(edited.as_bytes()).as_bytes().to_vec();
        assert_eq!(
            engine.store().file_hash(&key.root_id, &key.path).unwrap().as_deref(),
            Some(disk_hash.as_slice()),
            "the premise: the store's copy and the disk agree, so the token branch will SUCCEED",
        );
        let hidden = record_context(&engine).expect("the record survives the ingest");
        assert!(hidden.contains(old), "{hidden}");

        // A publication swaps the provider; the graph change marks the key.
        engine.replace_published_graph_context_provider(std::sync::Arc::new(NewGraph)).unwrap();
        engine.store().mark_context_dirty("code", &key.root_id, &key.path).unwrap();

        let stats = engine.refresh_dirty_contexts(&NewGraph, i64::MAX).unwrap();
        assert_eq!(stats.paths_transferred, 1, "the record took its own obligation");
        assert_eq!(stats.paths_cleared, 1, "and the store's mark is consumed as before");
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());
        // The store's copy was reindexed in place, with the new graph's context…
        let stored: Vec<_> = engine
            .store()
            .chunks_with_context_for_file("code", &key.root_id, &key.path)
            .unwrap()
            .into_iter()
            .map(|row| row.3)
            .collect();
        assert!(
            stored.iter().any(|context| context.as_deref().is_some_and(|c| c.contains(new))),
            "the token replacement rendered the store's copy: {stored:?}",
        );
        // …and the record, which this pass could not re-render, waits for its executor on the old
        // context — the obligation the pre-fix code left with nobody.
        let stale = record_context(&engine).expect("the record is still the carrier here");
        assert!(stale.contains(old), "{stale}");
        assert!(engine.workspace_overlay_dirty_paths().unwrap().contains(&key));

        // The executor settles it. The store's copy has caught up with the disk, so the point path
        // finds nothing left for the record to hide and lifts it (its own `BaselineEqual`): the key
        // is served by the repaired store copy from here on, and NO carrier is left on the old
        // graph. (Had the store still held the base version, the same mark would rebuild the record
        // instead — the case `a_token_claim_hands_overlay_served_keys_to_their_records` asserts.)
        crate::point_refresh::point_refresh_for_test(&engine).unwrap();
        assert!(engine.workspace_overlay_dirty_paths().unwrap().is_empty());
        assert!(
            record_context(&engine).is_none(),
            "a record with nothing left to hide is lifted, not left on the old context",
        );
        let served: Vec<_> = engine
            .store()
            .chunks_with_context_for_file("code", &key.root_id, &key.path)
            .unwrap()
            .into_iter()
            .filter_map(|row| row.3)
            .collect();
        assert!(
            served.iter().any(|context| context.contains(new)),
            "the context the key is served with is the new graph's: {served:?}",
        );
    }

    #[test]
    #[allow(
        clippy::type_complexity,
        reason = "the closure spells the checkpointed apply signature"
    )]
    fn fenced_context_refresh_preserves_completed_batch_and_clears_mark_only_after_retry() {
        use crate::{Chunk, ChunkKind, Store};

        struct NewContext;
        impl crate::ports::GraphContextProvider for NewContext {
            fn graph_context(&self, _rel: &str, _symbol: &str, _kind: &str) -> Option<String> {
                Some("new context".to_owned())
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        let chunks: Vec<_> = (0..=WORKSPACE_APPLY_BATCH_ROWS)
            .map(|index| Chunk {
                kind: ChunkKind::Procedure,
                name: format!("P{index}"),
                is_export: true,
                annotations: vec![],
                line_start: index as u32,
                line_end: index as u32 + 1,
                text: format!("Procedure P{index}()\nEndProcedure"),
            })
            .collect();
        let embeddings = vec![vec![1.0f32, 0.0, 0.0]; chunks.len()];
        let contexts = vec![Some("old context".to_owned()); chunks.len()];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file_with_context(
                    CONFIGURATION_ROOT_ID,
                    "Owned.bsl",
                    b"hash",
                    &chunks,
                    Some(&embeddings),
                    Some(&contexts),
                )
                .unwrap();
        }
        let engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();

        let mut admissions = 0;
        let mut checkpoints = 0;
        let mut virtual_now = 0u64;
        let mut heartbeat = 0u64;
        const VIRTUAL_STALE_AFTER: u64 = 60;
        let mut stop_before_second =
            |operation: &mut dyn FnMut(
                &mut dyn FnMut() -> ControlFlow<()>,
            ) -> ControlFlow<(), Result<(), SearchError>>| {
                admissions += 1;
                assert!(
                    virtual_now - heartbeat <= VIRTUAL_STALE_AFTER,
                    "the refreshed heartbeat keeps the live owner admissible"
                );
                if admissions == 2 {
                    return FenceOutcome::Released;
                }
                let mut checkpoint = || {
                    checkpoints += 1;
                    virtual_now += 31;
                    heartbeat = virtual_now;
                    ControlFlow::Continue(())
                };
                match operation(&mut checkpoint) {
                    ControlFlow::Break(()) => FenceOutcome::Released,
                    ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                }
            };
        let (partial, outcome) = engine
            .refresh_dirty_contexts_fenced(&NewContext, i64::MAX, false, &mut stop_before_second)
            .unwrap();
        assert!(matches!(outcome, FenceOutcome::Released));
        assert_eq!(admissions, 2, "65 chunk writes require a second fence");
        assert_eq!(checkpoints, 2, "the committed batch heartbeats before and after its write");
        assert!(virtual_now > VIRTUAL_STALE_AFTER, "the virtual refresh exceeds stale interval");
        assert_eq!(partial.chunks_updated, WORKSPACE_APPLY_BATCH_ROWS);
        assert_eq!(partial.paths_cleared, 0);
        assert_eq!(
            engine.store().load_pending_embedding_documents("code").unwrap().len(),
            WORKSPACE_APPLY_BATCH_ROWS,
            "the completed batch remains visible"
        );
        assert!(
            engine
                .context_dirty_paths("code")
                .unwrap()
                .contains(&FileKey::configuration("Owned.bsl")),
            "the path mark survives until its last chunk is committed"
        );

        let mut retry_admissions = 0;
        let mut retry = |operation: &mut dyn FnMut(
            &mut dyn FnMut() -> ControlFlow<()>,
        )
            -> ControlFlow<(), Result<(), SearchError>>| {
            retry_admissions += 1;
            let mut checkpoint = || ControlFlow::Continue(());
            match operation(&mut checkpoint) {
                ControlFlow::Break(()) => FenceOutcome::Released,
                ControlFlow::Continue(result) => FenceOutcome::Applied(result),
            }
        };
        let (completed, outcome) =
            engine.refresh_dirty_contexts_fenced(&NewContext, i64::MAX, false, &mut retry).unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        assert_eq!(retry_admissions, 1, "the retry writes only the unfinished tail and clear");
        assert_eq!(completed.chunks_updated, 1);
        assert_eq!(completed.paths_cleared, 1);
        assert!(engine.context_dirty_paths("code").unwrap().is_empty());
        assert_eq!(
            engine.store().load_pending_embedding_documents("code").unwrap().len(),
            WORKSPACE_APPLY_BATCH_ROWS + 1
        );
    }

    #[test]
    fn token_context_refresh_refusal_keeps_source_vectors_and_dirty_mark() {
        let Ok(tokenizer_path) = std::env::var("USER2_TOKENIZER_JSON") else { return };
        const TOKENIZER_SHA256: &str =
            "80d0433a2cfc55a4561b0e98b6f822decc48c9d457db498837223f9385ef3aff";
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        struct OversizedContext(String);
        impl crate::ports::GraphContextProvider for OversizedContext {
            fn graph_context(&self, _rel: &str, _symbol: &str, _kind: &str) -> Option<String> {
                Some(self.0.clone())
            }
        }

        let token_policy =
            TokenPolicy::load(Path::new(&tokenizer_path), TOKENIZER_SHA256, 8192).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let running = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(AtomicUsize::new(0));
        let server_running = Arc::clone(&running);
        let server_requests = Arc::clone(&requests);
        let server = std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    server_requests.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        );
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if !server_running.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err(error) => panic!("fake embedding endpoint failed: {error}"),
            }
        });

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let source = "Процедура Owned()\n    Возврат;\nКонецПроцедуры\n";
        std::fs::write(workspace.join("Owned.bsl"), source).unwrap();
        let config = SearchConfig {
            embedder: EmbedderConfig {
                base_url: endpoint,
                dim: Some(2),
                token_policy: Some(token_policy.clone()),
                ..EmbedderConfig::default()
            },
            execution: EmbeddingExecutionPolicy::default(),
        };
        let embedder = Embedder::new(config.embedder.clone());
        let key = FileKey::configuration("Owned.bsl");
        let mut check_singleton = |input: &str| embedder.check_singleton_input(input);
        let documents = crate::document::prepare_file_documents(
            &key,
            source,
            None,
            &token_policy,
            embedder.document_prefix(),
            &mut check_singleton,
        )
        .unwrap();
        assert!(documents.iter().any(|document| document.kind == "procedure"));
        let (chunks, contexts, spans) = crate::document::chunks_contexts_and_spans(&documents);
        let vectors = vec![vec![0.5_f32, 0.25]; chunks.len()];
        let claim = embedder.token_layout_claim().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file_with_identity_and_source_spans(
                    CONFIGURATION_ROOT_ID,
                    "Owned.bsl",
                    blake3::hash(source.as_bytes()).as_bytes(),
                    &chunks,
                    Some(&vectors),
                    Some(&contexts),
                    embedder.model_id(),
                    2,
                    Some(claim),
                    &spans,
                )
                .unwrap();
        }
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(&workspace);
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();
        let before_documents = engine
            .store()
            .load_indexed_documents_with_token_layout_claim(Some("code"), Some(claim))
            .unwrap();
        let before_embeddings = engine
            .store()
            .load_all_embeddings_with_profile_and_token_layout(claim, 2, Some(claim))
            .unwrap();
        let before_generation = engine.store().embedding_generation().unwrap();

        let stats = engine
            .refresh_dirty_contexts(&OversizedContext("контекст ".repeat(20_000)), i64::MAX)
            .unwrap();
        assert_eq!(stats.paths_cleared, 0);
        assert_eq!(stats.chunks_updated, 0);
        assert!(
            engine.context_dirty_paths("code").unwrap().contains(&key),
            "context preparation refusal must retain its retry obligation"
        );
        assert_eq!(
            engine
                .store()
                .load_indexed_documents_with_token_layout_claim(Some("code"), Some(claim))
                .unwrap(),
            before_documents,
            "refused context must preserve exact source text and spans"
        );
        assert_eq!(
            engine
                .store()
                .load_all_embeddings_with_profile_and_token_layout(claim, 2, Some(claim))
                .unwrap(),
            before_embeddings,
            "refused context must preserve persisted vector rows"
        );
        assert_eq!(engine.store().embedding_generation().unwrap(), before_generation);
        std::thread::sleep(Duration::from_millis(20));
        running.store(false, Ordering::SeqCst);
        server.join().unwrap();
        assert_eq!(
            requests.load(Ordering::SeqCst),
            0,
            "context refusal must not request embeddings"
        );
    }

    /// A render FAILURE (transient — the graph DB could not be read) must NOT clear the
    /// path's dirty mark: the next graph publish has to retry it. A legitimate `Ok(None)`
    /// still clears. Without keeping the mark, a one-off graph-read error would silently
    /// drop the `.xml` edit's re-render forever.
    #[test]
    fn refresh_dirty_contexts_keeps_the_mark_when_render_fails() {
        use crate::{Chunk, ChunkKind, Store};

        struct Failing;
        impl crate::ports::GraphContextProvider for Failing {
            fn graph_context(&self, _rel: &str, _sym: &str, _kind: &str) -> Option<String> {
                None
            }
            fn try_graph_context(
                &self,
                _rel: &str,
                _sym: &str,
                _kind: &str,
            ) -> Result<Option<String>, crate::GraphContextError> {
                Err(crate::GraphContextError("graph db unreadable".to_owned()))
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file_with_context(
                    CONFIGURATION_ROOT_ID,
                    "Owned.bsl",
                    b"h1",
                    &[Chunk {
                        kind: ChunkKind::Procedure,
                        name: "П".to_owned(),
                        is_export: true,
                        annotations: vec![],
                        line_start: 0,
                        line_end: 1,
                        text: "Процедура П()\nКонецПроцедуры".to_owned(),
                    }],
                    None,
                    Some(&[Some("старый контекст".to_owned())]),
                )
                .unwrap();
        }

        let engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();

        let stats = engine.refresh_dirty_contexts(&Failing, i64::MAX).unwrap();
        assert_eq!(stats.paths_cleared, 0, "a failed render clears no path");
        assert_eq!(stats.chunks_updated, 0);
        assert_eq!(stats.cleared_embeddings, 0);
        assert!(
            engine
                .context_dirty_paths("code")
                .unwrap()
                .contains(&FileKey::configuration("Owned.bsl")),
            "the mark survives a render failure so the next publish retries it",
        );
    }

    /// A mark stamped AFTER a build captured its start-seq is not consumed by that build's
    /// publish (its seq exceeds the bound) and IS consumed by the next build (whose start-seq
    /// covers it). This is the race a stale `.xml` drift lands in: it must not be cleared
    /// against a graph that predates it. Reverting the `seq <= seq_bound` bound on the read
    /// (consuming every mark) makes the later mark vanish in the first round and this fails.
    #[test]
    fn refresh_bounded_by_start_seq_excludes_later_marks_and_consumes_them_next_round() {
        struct NoContext;
        impl crate::ports::GraphContextProvider for NoContext {
            fn graph_context(&self, _rel: &str, _sym: &str, _kind: &str) -> Option<String> {
                None
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        let engine = SearchEngine::fts_only(&db_path).unwrap();

        // A build captures its start-seq AFTER the first drift marked A, but BEFORE a second
        // drift marks B (as if B's `.xml` landed while this build was already reading disk).
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "A.bsl").unwrap();
        let build_start_seq = engine.mark_seq_handle().load(std::sync::atomic::Ordering::SeqCst);
        engine.store().mark_context_dirty("code", CONFIGURATION_ROOT_ID, "B.bsl").unwrap();
        let next_build_seq = engine.mark_seq_handle().load(std::sync::atomic::Ordering::SeqCst);
        assert!(next_build_seq > build_start_seq, "the later mark got a higher seq");

        // The build's publish consumes only A (seq <= its start-seq); B is left for a later
        // build so it is never cleared against this pre-drift graph.
        let stats = engine.refresh_dirty_contexts(&NoContext, build_start_seq).unwrap();
        assert_eq!(stats.paths_cleared, 1, "only the mark at or below the bound is consumed");
        let dirty = engine.context_dirty_paths("code").unwrap();
        assert!(
            !dirty.contains(&FileKey::configuration("A.bsl")),
            "A was within the bound and is cleared"
        );
        assert!(
            dirty.contains(&FileKey::configuration("B.bsl")),
            "B was stamped after build start and survives"
        );

        // The next build's start-seq covers B, so its publish consumes it.
        let stats = engine.refresh_dirty_contexts(&NoContext, next_build_seq).unwrap();
        assert_eq!(stats.paths_cleared, 1, "the follow-up build consumes the deferred mark");
        assert!(
            engine.context_dirty_paths("code").unwrap().is_empty(),
            "every mark is consumed once a build's start-seq covers it",
        );
    }

    /// A structural rescan reconciles the store against disk: a file deleted during a lost
    /// watch window (hub overflow / subtree removal) — absent from the freshly walked set —
    /// is removed (FTS rows dropped, live vector evicted, baseline copy hidden); a file still
    /// present is untouched. Without this, a deleted file lingers in the index forever.
    #[test]
    fn reconcile_workspace_files_removes_stored_but_gone_files() {
        use crate::embedder::EmbedderConfig;
        use crate::{Chunk, ChunkKind, Store};

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let chunk = |name: &str| Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec![],
            line_start: 0,
            line_end: 1,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        };
        let vec_a = vec![1.0f32, 0.0, 0.0];
        let vec_b = vec![0.0f32, 1.0, 0.0];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "Gone.bsl",
                    b"ha",
                    &[chunk("Ушедшая")],
                    Some(std::slice::from_ref(&vec_a)),
                )
                .unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "Kept.bsl",
                    b"hb",
                    &[chunk("Оставшаяся")],
                    Some(std::slice::from_ref(&vec_b)),
                )
                .unwrap();
        }

        let config = crate::SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: crate::EmbeddingExecutionPolicy::default(),
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);
        assert_eq!(engine.file_count().unwrap(), 2, "both files indexed");

        // The rescan walked only the surviving file; `Gone.bsl` is absent from disk.
        let mut present = std::collections::HashSet::new();
        present.insert(workspace.join("Kept.bsl"));

        let removed = engine.reconcile_workspace_files(&present).unwrap();
        assert_eq!(removed, 1, "exactly the stored-but-gone file is reconciled out");

        assert_eq!(engine.file_count().unwrap(), 1, "only the surviving file remains");
        assert!(
            engine.text_search("Ушедшая", 10, Some("code")).unwrap().is_empty(),
            "the gone file no longer appears in FTS results",
        );
        assert!(
            !engine.text_search("Оставшаяся", 10, Some("code")).unwrap().is_empty(),
            "the surviving file is intact",
        );
        // The gone file's vector answers nothing; the survivor's still does.
        let hits = engine.search_with_embedding(&vec_a, 5, None).unwrap();
        assert!(
            hits.iter().all(|h| h.symbol_name != "Ушедшая"),
            "the reconciled file's vector is evicted from the live index: {hits:?}",
        );
    }

    /// Indexed files with their store rows, as a boot walk would have left them. Seeded in
    /// ONE call: the collection sync is a whole-collection operation, so a second call would
    /// evict what the first one wrote.
    fn seed_rows(engine: &mut SearchEngine, paths: &[&str]) {
        let documents: Vec<IndexedDocument> = paths
            .iter()
            .map(|path| IndexedDocument {
                collection: "code".to_owned(),
                root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                path: (*path).to_owned(),
                symbol_name: "П".to_owned(),
                kind: "procedure".to_owned(),
                line_start: 0,
                line_end: 1,
                text: "Процедура П()\nКонецПроцедуры".to_owned(),
                content_hash: "h".to_owned(),
                graph_context: None,
                source_span: None,
            })
            .collect();
        engine.sync_indexed_documents_in_collection("code", &documents, None).unwrap();
    }

    /// Retracting the fingerprint row used to be best effort: its failure was logged and the
    /// removal reported success, leaving a row that claims the file was verified — enough for
    /// a namesake at the same size and mtime to inherit the claim across a restart.
    #[test]
    fn a_denied_fingerprint_retraction_fails_the_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        seed_rows(&mut engine, &["Removed.bsl"]);
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "",
                &HashMap::from([(
                    FileKey::configuration("Removed.bsl"),
                    crate::store::PersistedFingerprint {
                        file_size: 7,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: workspace.join("Removed.bsl").display().to_string(),
                    },
                )]),
            )
            .unwrap();

        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        saboteur
            .execute_batch(
                "CREATE TRIGGER deny_fp_delete BEFORE DELETE ON overlay_fingerprint_cache \
                 BEGIN SELECT RAISE(FAIL, 'deny'); END;",
            )
            .unwrap();

        assert!(
            engine.reconcile_workspace_files(&HashSet::new()).is_err(),
            "a carrier left populated is not a successful removal",
        );
        assert_eq!(engine.file_count().unwrap(), 1, "the row survives as evidence for a retry");
    }

    /// Evicting the dead file's vectors is the one step whose retry dies with the store row:
    /// the chunk ids come from that row, and the dirty mark only ever reaches the overlay.
    /// The seam fires BEFORE the eviction, so the test states what a real failure leaves —
    /// the vector still answering — instead of asserting it after the vectors are already out.
    #[test]
    fn a_failed_vector_eviction_fails_the_removal_and_keeps_the_row() {
        use crate::embedder::EmbedderConfig;
        use crate::{Chunk, ChunkKind, Store};

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let vector = vec![1.0f32, 0.0, 0.0];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "Removed.bsl",
                    b"h",
                    &[Chunk {
                        kind: ChunkKind::Procedure,
                        name: "Ушедшая".to_owned(),
                        is_export: true,
                        annotations: vec![],
                        line_start: 0,
                        line_end: 1,
                        text: "Процедура Ушедшая()\nКонецПроцедуры".to_owned(),
                    }],
                    Some(std::slice::from_ref(&vector)),
                )
                .unwrap();
        }
        let config = crate::SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: crate::EmbeddingExecutionPolicy::default(),
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(workspace);

        FORCE_VECTOR_REMOVE_ERROR.with(|flag| flag.set(true));
        let outcome = engine.reconcile_workspace_files(&HashSet::new());
        FORCE_VECTOR_REMOVE_ERROR.with(|flag| flag.set(false));

        assert!(outcome.is_err(), "a vector left in the live index is not a successful removal");
        assert_eq!(engine.file_count().unwrap(), 1, "the row survives as evidence for a retry");
        assert!(
            engine
                .search_with_embedding(&vector, 5, None)
                .unwrap()
                .iter()
                .any(|hit| hit.symbol_name == "Ушедшая"),
            "the failure left the vector in the live index — which is what makes it a failure",
        );
        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            1,
            "the retry finds the key exactly where the failed pass left it",
        );
        assert!(
            engine
                .search_with_embedding(&vector, 5, None)
                .unwrap()
                .iter()
                .all(|hit| hit.symbol_name != "Ушедшая"),
            "and the successful retry evicts it",
        );
    }

    /// A carrier that could not be READ leaves its keys out of the sweep entirely, so the
    /// reading must fail loudly: reporting a clean reconcile after skipping a carrier is worse
    /// than reporting nothing.
    #[test]
    fn an_unreadable_overlay_fails_the_reconcile_instead_of_sweeping_without_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("AfterBoot.bsl");
        fs::write(&file, "Процедура ПослеСтарта()\nКонецПроцедуры").unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        engine.refresh_workspace_overlay_snapshot(false).unwrap();

        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = engine.workspace_overlay_cache.lock().unwrap();
            panic!("poison the overlay lock");
        }));
        std::panic::set_hook(hook);

        fs::remove_file(&file).unwrap();
        assert!(
            engine.reconcile_workspace_files(&HashSet::new()).is_err(),
            "a sweep that could not read a carrier is not a successful sweep",
        );
    }

    /// The manifest is a carrier only where it is served, so a local reconcile must not
    /// depend on it: an inherited header left broken on disk would otherwise block the sweep
    /// of the carriers this mode does have.
    #[test]
    fn a_local_reconcile_ignores_an_unreadable_inactive_manifest() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        seed_rows(&mut engine, &["Gone.bsl"]);

        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        saboteur.execute_batch("DROP TABLE baseline_manifest").unwrap();

        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            1,
            "the local carriers are swept whatever state an unserved manifest is in",
        );
    }

    /// A manifest header this engine cannot read is not an absent header. Reading the
    /// fingerprint rows under the empty id that an absent header yields would treat every
    /// existing row as another snapshot's and CLEAR the cache — the reconcile would destroy
    /// the evidence a retry needs while reporting a failure.
    #[test]
    fn an_unreadable_manifest_header_leaves_the_fingerprint_rows_alone() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "A.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "snap",
                &HashMap::from([(
                    FileKey::configuration("A.bsl"),
                    crate::store::PersistedFingerprint {
                        file_size: 7,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: workspace.join("A.bsl").display().to_string(),
                    },
                )]),
            )
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();

        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        saboteur.execute_batch("DROP TABLE baseline_manifest").unwrap();

        assert!(engine.reconcile_workspace_files(&HashSet::new()).is_err(), "the failure is told");
        let surviving: i64 = saboteur
            .query_row("SELECT COUNT(*) FROM overlay_fingerprint_cache", [], |row| row.get(0))
            .unwrap();
        assert_eq!(surviving, 1, "the fingerprint row a retry needs was not swept away");
    }

    /// A manifest that cannot be read is not evidence that there is no baseline copy. Taken
    /// as one, the removal would skip the hiding and the copy would keep being served — while
    /// the caller was told the file is gone.
    #[test]
    fn an_unreadable_manifest_fails_the_removal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("Removed.bsl");
        fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        seed_rows(&mut engine, &["Removed.bsl"]);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Removed.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();

        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        saboteur.execute_batch("DROP TABLE baseline_manifest_files").unwrap();

        fs::remove_file(&file).unwrap();
        assert!(
            engine.remove_workspace_path(&file).is_err(),
            "a removal that could not weigh the baseline is not a success",
        );
    }

    /// A reconcile is a batch: one key it cannot remove must not cost the others their pass.
    /// The failure is still reported — it just no longer strands the tail.
    #[test]
    fn a_reconcile_batch_outlives_a_failing_key() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        seed_rows(&mut engine, &["AFailing.bsl", "BHealthy.bsl"]);
        // The fallible store step before the row goes needs a row to fail on: both keys get a
        // fingerprint entry, so the denial below lands on a step the removal really takes.
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "snap",
                &HashMap::from([
                    (
                        FileKey::configuration("AFailing.bsl"),
                        crate::store::PersistedFingerprint {
                            file_size: 1,
                            file_mtime_secs: 1,
                            file_mtime_nanos: 0,
                            content_fingerprint: "fp".to_owned(),
                            canonical: "AFailing.bsl".to_owned(),
                        },
                    ),
                    (
                        FileKey::configuration("BHealthy.bsl"),
                        crate::store::PersistedFingerprint {
                            file_size: 1,
                            file_mtime_secs: 1,
                            file_mtime_nanos: 0,
                            content_fingerprint: "fp".to_owned(),
                            canonical: "BHealthy.bsl".to_owned(),
                        },
                    ),
                ]),
            )
            .unwrap();

        // Denied for exactly one key, so the batch has both a failing and a healthy member.
        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        saboteur
            .execute_batch(
                "CREATE TRIGGER deny_one_fingerprint BEFORE DELETE ON overlay_fingerprint_cache \
                 WHEN OLD.path = 'AFailing.bsl' BEGIN SELECT RAISE(FAIL, 'deny'); END;",
            )
            .unwrap();

        assert!(engine.reconcile_workspace_files(&HashSet::new()).is_err(), "the failure is told");
        assert_eq!(
            engine.file_count().unwrap(),
            1,
            "the healthy key was removed despite the earlier failure",
        );
        assert!(
            engine
                .store()
                .all_files_in_collection("code")
                .unwrap()
                .iter()
                .any(|(key, _)| key.path == "AFailing.bsl"),
            "and the failing one is the one left behind",
        );
    }

    /// A file indexed AFTER boot lives in the overlay alone — the store rows stop growing
    /// once the daemon is up — so a reconcile that walks the rows cannot see it, and its
    /// entry keeps serving a file that is gone from disk.
    #[test]
    fn a_reconcile_removes_a_key_known_only_to_the_overlay() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("AfterBoot.bsl");
        fs::write(&file, "Процедура ПослеСтарта()\nКонецПроцедуры").unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        engine.refresh_workspace_overlay_snapshot(false).unwrap();
        let key = FileKey::configuration("AfterBoot.bsl");
        assert_eq!(engine.file_count().unwrap(), 0, "no boot walk ever wrote a row");
        assert!(
            engine.carrier_keys().unwrap().carriers_of(&key).contains(&KeyCarrier::OverlayEntry),
            "the overlay is the only carrier that knows this file",
        );

        fs::remove_file(&file).unwrap();
        let removed = engine.reconcile_workspace_files(&HashSet::new()).unwrap();

        assert_eq!(removed, 1, "the overlay-only key is reconciled out");
        assert!(
            engine.carrier_keys().unwrap().carriers_of(&key).is_empty(),
            "no carrier still knows it",
        );
    }

    /// The fingerprint row outlives its entry: an entry that matched the baseline is dropped
    /// while its row stays behind asserting the file was verified. Left alone, that row lets
    /// a namesake recreated at the same size and mtime inherit the claim across a restart.
    #[test]
    fn a_reconcile_removes_a_key_known_only_to_the_fingerprint_row() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        let key = FileKey::configuration("OnlyFingerprint.bsl");
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "",
                &HashMap::from([(
                    key.clone(),
                    crate::store::PersistedFingerprint {
                        file_size: 7,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: workspace.join("OnlyFingerprint.bsl").display().to_string(),
                    },
                )]),
            )
            .unwrap();
        assert_eq!(
            engine.carrier_keys().unwrap().carriers_of(&key),
            vec![KeyCarrier::FingerprintRow],
            "the fingerprint row is the only carrier",
        );

        let removed = engine.reconcile_workspace_files(&HashSet::new()).unwrap();

        assert_eq!(removed, 1, "the fingerprint-only key is reconciled out");
        assert!(
            engine.carrier_keys().unwrap().carriers_of(&key).is_empty(),
            "no carrier still knows it",
        );
    }

    /// Against a remote baseline the local rows are cleared on boot, so the manifest is the
    /// only carrier there is. A reconcile blind to it removes nothing at all, and a file
    /// deleted locally keeps arriving from the baseline.
    #[test]
    fn a_reconcile_hides_a_key_known_only_to_the_served_manifest() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Deleted.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        let key = FileKey::configuration("Deleted.bsl");

        let removed = engine.reconcile_workspace_files(&HashSet::new()).unwrap();

        assert_eq!(removed, 1, "the manifest-only key is reconciled out");
        assert!(
            engine.workspace_overlay_cache.lock().unwrap().hidden_keys().contains(&key),
            "removing a manifest-only key is expressed by hiding its baseline copy",
        );
    }

    /// A vanished directory takes its files with it, whichever carrier happens to know
    /// them — and takes nothing that merely starts with the same text. `Dir2` is not
    /// inside `Dir`, so a removal comparing paths as text instead of components would
    /// erase a directory nobody touched.
    #[test]
    fn removing_a_subtree_clears_its_carriers_and_spares_a_namesake_directory() {
        use crate::{Chunk, ChunkKind, Store};

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        fs::create_dir(workspace.join("Dir")).unwrap();
        fs::create_dir(workspace.join("Dir2")).unwrap();
        let chunk = |name: &str| Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec![],
            line_start: 0,
            line_end: 1,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        };
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(CONFIGURATION_ROOT_ID, "Dir/Row.bsl", b"ha", &[chunk("Строка")], None)
                .unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "Dir2/Keep.bsl",
                    b"hb",
                    &[chunk("Соседка")],
                    None,
                )
                .unwrap();
        }
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();

        // One key per carrier, so a removal that walks a single carrier cannot pass.
        let live = workspace.join("Dir/Live.bsl");
        fs::write(&live, "Процедура Живая()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&live).unwrap());
        engine.refresh_workspace_overlay_snapshot(false).unwrap();
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "",
                &HashMap::from([(
                    FileKey::configuration("Dir/Print.bsl"),
                    crate::store::PersistedFingerprint {
                        file_size: 7,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: workspace.join("Dir/Print.bsl").display().to_string(),
                    },
                )]),
            )
            .unwrap();

        let row = FileKey::configuration("Dir/Row.bsl");
        let overlay = FileKey::configuration("Dir/Live.bsl");
        let fingerprint = FileKey::configuration("Dir/Print.bsl");
        let beside = FileKey::configuration("Dir2/Keep.bsl");
        let carriers = engine.carrier_keys().unwrap();
        assert!(carriers.carriers_of(&row).contains(&KeyCarrier::StoreRow));
        assert!(carriers.carriers_of(&overlay).contains(&KeyCarrier::OverlayEntry));
        assert!(carriers.carriers_of(&fingerprint).contains(&KeyCarrier::FingerprintRow));

        // The directory is what vanished; the removal answers per key, so its one file that
        // existed has to go with it.
        fs::remove_dir_all(workspace.join("Dir")).unwrap();
        let removed = engine.remove_vanished_under(&[workspace.join("Dir")]).unwrap();

        assert_eq!(removed, 3, "every carrier under the directory gave up its key");
        let carriers = engine.carrier_keys().unwrap();
        for key in [&row, &overlay, &fingerprint] {
            assert!(carriers.carriers_of(key).is_empty(), "{key:?} is still known to a carrier");
        }
        assert!(!carriers.carriers_of(&beside).is_empty(), "the namesake directory is untouched");
        assert!(
            !engine.text_search("Соседка", 10, Some("code")).unwrap().is_empty(),
            "and its file still answers searches",
        );
    }

    /// A root can vanish as a whole — an extension directory deleted, a configuration that
    /// IS the workspace. Attribution answers "which root owns this file", and a root owns no
    /// file at its own path, so asking it about the root itself yields nothing: the removal
    /// has to take the root's own keys, not just the keys under some enclosing root.
    #[test]
    fn removing_a_registered_root_clears_the_files_it_held() {
        use crate::{Chunk, ChunkKind, Store};

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("src/cf");
        let extension = workspace.join("ext");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let db_path = workspace.join("bsl-search.db");

        let (roots, rejected) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        assert!(rejected.is_empty(), "both roots are registered");
        let extension_id = roots
            .entries()
            .find(|(_, declared)| *declared == extension)
            .map(|(id, _)| id.to_owned())
            .expect("the extension root is registered");
        {
            let mut store = Store::open(&db_path).unwrap();
            let mut index = |root_id: &str, path: &str, name: &str| {
                store
                    .reindex_file(
                        root_id,
                        path,
                        b"h",
                        &[Chunk {
                            kind: ChunkKind::Procedure,
                            name: name.to_owned(),
                            is_export: true,
                            annotations: vec![],
                            line_start: 0,
                            line_end: 1,
                            text: format!("Процедура {name}()\nКонецПроцедуры"),
                        }],
                        None,
                    )
                    .unwrap();
            };
            index(&extension_id, "A.bsl", "ИзРасширения");
            index(CONFIGURATION_ROOT_ID, "B.bsl", "ИзКонфигурации");
        }
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_roots(roots);

        fs::remove_dir_all(&extension).unwrap();
        let removed = engine.remove_vanished_under(std::slice::from_ref(&extension)).unwrap();

        assert_eq!(removed, 1, "the vanished root gave up its file");
        assert!(
            engine.text_search("ИзРасширения", 10, Some("code")).unwrap().is_empty(),
            "a root that vanished stops answering searches",
        );
        assert!(
            !engine.text_search("ИзКонфигурации", 10, Some("code")).unwrap().is_empty(),
            "the other root is untouched",
        );
    }

    /// A file proven present but unreadable leaves only an obligation to re-read it. If the
    /// directory it lived in is gone, that obligation is for a file that no longer exists —
    /// and nothing else records the key at all.
    #[cfg(unix)]
    #[test]
    fn removing_a_subtree_clears_an_obligation_to_re_read_a_file_under_it() {
        use std::os::unix::fs::PermissionsExt;

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::create_dir(workspace.join("Dir")).unwrap();
        let unread = workspace.join("Dir/Unread.bsl");
        fs::write(&unread, "Процедура Непрочтённая()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();
        assert!(engine.mark_workspace_path_dirty(&unread).unwrap());
        fs::set_permissions(&unread, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&unread).is_ok() {
            // Running as root: permissions cannot make the file unreadable.
            fs::set_permissions(&unread, fs::Permissions::from_mode(0o644)).unwrap();
            return;
        }
        engine.refresh_workspace_overlay_snapshot(false).unwrap();
        fs::set_permissions(&unread, fs::Permissions::from_mode(0o644)).unwrap();

        let key = FileKey::configuration("Dir/Unread.bsl");
        assert_eq!(
            engine.carrier_keys().unwrap().carriers_of(&key),
            vec![KeyCarrier::UnreadObligation],
            "the standing obligation is the only carrier",
        );

        // The obligation outlives the file: the directory goes, and with it any hope of
        // ever re-reading what was owed.
        fs::remove_dir_all(workspace.join("Dir")).unwrap();
        let removed = engine.remove_vanished_under(&[workspace.join("Dir")]).unwrap();

        assert_eq!(removed, 1, "the obligation-only key is removed with its directory");
        assert!(
            engine.carrier_keys().unwrap().carriers_of(&key).is_empty(),
            "no carrier still knows it",
        );
    }

    /// Against a remote baseline the manifest is the only carrier there is, and a removal
    /// there is expressed by hiding rather than by deleting someone else's row.
    #[test]
    fn removing_a_subtree_hides_the_baseline_copies_under_it() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        engine.set_workspace_root(workspace);
        let baseline_file = |path: &str, id: &str| crate::BaselineManifestFile {
            root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
            collection: "code".to_owned(),
            path: path.to_owned(),
            file_fingerprint: "fp-file".to_owned(),
            document_count: 1,
            file_object_id: id.to_owned(),
        };
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![
                    baseline_file("Dir/Deleted.bsl", "obj-1"),
                    baseline_file("Dir2/Kept.bsl", "obj-2"),
                ],
            })
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();

        let removed = engine.remove_vanished_under(&[workspace.join("Dir")]).unwrap();

        assert_eq!(removed, 1, "only the baseline copy under the directory is removed");
        let hidden = engine.workspace_overlay_cache.lock().unwrap().hidden_keys();
        assert!(
            hidden.contains(&FileKey::configuration("Dir/Deleted.bsl")),
            "the baseline copy under the gone directory stops being served",
        );
        assert!(
            !hidden.contains(&FileKey::configuration("Dir2/Kept.bsl")),
            "the namesake directory's baseline copy is untouched",
        );
    }

    /// The manifest deliberately survives a mode switch, so its rows prove nothing to an
    /// engine that does not serve it. Reading them anyway would make a local engine remove
    /// ghosts of another mode's corpus.
    #[test]
    fn an_inherited_manifest_yields_no_candidates_in_the_local_mode() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "stale-snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Ghost.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();

        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            0,
            "an inherited manifest is not evidence in the local mode",
        );
        // The positive control: the very same rows DO yield a candidate once served, so the
        // assertion above cannot be satisfied by never reading the manifest at all.
        engine.set_serves_external_baseline(true).unwrap();
        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            1,
            "served, the same manifest yields its key",
        );
    }

    /// Removing a manifest-only key cannot delete its row — the manifest is a snapshot of
    /// someone else's corpus — so the key survives its own removal. Re-selecting it every
    /// time would grow the removal count and the retry obligations without a single change
    /// to what search serves.
    #[test]
    fn a_second_reconcile_over_an_unchanged_tree_removes_nothing() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Deleted.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();

        assert_eq!(engine.reconcile_workspace_files(&HashSet::new()).unwrap(), 1);
        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            0,
            "the second pass has nothing left to do",
        );
    }

    /// Hiding proves a file is absent from disk, NOT that its carriers were cleared: a clean
    /// full pass hides a baseline key it did not see without touching the store row. Treating
    /// a hidden key as already settled would leave that row, its chunks and its vectors alive
    /// for good.
    #[test]
    fn a_hidden_key_whose_row_survives_is_still_a_candidate() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("Hidden.bsl");
        fs::write(&file, "Процедура Спрятанная()\nКонецПроцедуры").unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        let key = FileKey::configuration("Hidden.bsl");
        assert_eq!(engine.file_count().unwrap(), 1, "the boot walk wrote its row");

        // A clean full pass over a tree the file has left: it hides the baseline key and
        // leaves the row exactly as it was.
        fs::remove_file(&file).unwrap();
        engine.refresh_workspace_overlay_snapshot(true).unwrap();
        assert!(
            engine.workspace_overlay_cache.lock().unwrap().hidden_keys().contains(&key),
            "the clean pass hid the vanished baseline key",
        );
        assert_eq!(engine.file_count().unwrap(), 1, "the row survived the pass untouched");

        assert_eq!(
            engine.reconcile_workspace_files(&HashSet::new()).unwrap(),
            1,
            "hiding does not excuse the row from reconciliation",
        );
        assert_eq!(engine.file_count().unwrap(), 0, "the row is gone");
    }

    /// The reconcile grew its candidate set, so what it must NOT do grew with it: a file
    /// present on disk stays, however many carriers know about it.
    #[test]
    fn a_reconcile_keeps_an_overlay_only_file_that_is_still_on_disk() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("Alive.bsl");
        fs::write(&file, "Процедура Живая()\nКонецПроцедуры").unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine.initialize_workspace_overlay_clean().unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        engine.refresh_workspace_overlay_snapshot(false).unwrap();
        let key = FileKey::configuration("Alive.bsl");

        let present = HashSet::from([file.clone()]);
        assert_eq!(
            engine.reconcile_workspace_files(&present).unwrap(),
            0,
            "a file the walk found is never removed",
        );
        assert!(
            !engine.carrier_keys().unwrap().carriers_of(&key).is_empty(),
            "its overlay entry is intact",
        );
    }

    /// A workspace removal HIDES a baseline (Postgres-mode) copy of the same path so it
    /// cannot resurrect the locally-deleted file. The hiding lives in the overlay — the
    /// negative carrier the store used to keep beside it was written and never read
    /// (github#233) — so the promise is pinned where it is actually delivered.
    #[test]
    fn remove_workspace_path_hides_a_baseline_hit_so_it_cannot_resurrect() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        // A baseline copy is what makes the hiding mean anything: a key outside the manifest
        // has nothing to hide unless a local entry of its own is being replaced.
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: None,
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Removed.bsl".to_owned(),
                    file_fingerprint: "fp-file".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();
        engine
            .sync_indexed_documents_in_collection(
                "code",
                &[IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "Removed.bsl".to_owned(),
                    symbol_name: "П".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 0,
                    line_end: 1,
                    text: "Процедура П()\nКонецПроцедуры".to_owned(),
                    content_hash: "h".to_owned(),
                    graph_context: None,
                    source_span: None,
                }],
                None,
            )
            .unwrap();

        assert!(engine.remove_workspace_path(workspace.join("Removed.bsl")).unwrap());

        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(
            stats.hidden_paths, 1,
            "the deleted path's baseline copy stays hidden so it cannot resurrect",
        );
        assert_eq!(
            stats.deleted_files, 1,
            "and the hiding is what carries the deletion, since no local entry is left",
        );
    }

    /// Two roots whose declared nesting is the reverse of their canonical one: an
    /// outer root reached through an alias, and an inner root registered under the
    /// alias's real path. A file deleted there cannot be canonicalized, and ranking
    /// the roots by their declared spellings alone would pick the outer one — so the
    /// removal would drop a key nobody ever wrote and leave the real row serving
    /// a dead hit.
    #[cfg(unix)]
    #[test]
    fn a_deletion_reached_through_an_alias_removes_the_row_the_file_lived_under() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        fs::create_dir_all(&configuration).unwrap();
        let outer = outside.path().join("outer");
        let inner = outer.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let alias = workspace.join("alias");
        std::os::unix::fs::symlink(&outer, &alias).unwrap();

        let file = inner.join("X.bsl");
        fs::write(&file, "Процедура П()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, rejected) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            &[alias.clone(), inner.clone()],
        );
        assert!(rejected.is_empty(), "both roots register: {rejected:?}");
        engine.set_workspace_roots(roots);

        // The file is stored under the root it physically lives in, which is what
        // the walk would have attributed it to.
        let lived_under =
            engine.workspace_file_key(&file).expect("a live file attributes to its own root");
        engine.store().upsert_file(&lived_under.root_id, &lived_under.path, b"h", "code").unwrap();
        assert_eq!(engine.file_count().unwrap(), 1);

        fs::remove_file(&file).unwrap();
        assert!(engine.remove_workspace_path(alias.join("inner/X.bsl")).unwrap());

        assert_eq!(
            engine.file_count().unwrap(),
            0,
            "the row of the root the file lived under is the one removed",
        );
    }

    /// The same argument one level up: a DIRECTORY removed through an alias must reach the
    /// keys of the root its files physically lived under. Declared spellings alone hand the
    /// subtree to the alias root, whose keys are not the ones in the store.
    #[cfg(unix)]
    #[test]
    fn a_subtree_removed_through_an_alias_clears_the_root_it_lived_under() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        fs::create_dir_all(&configuration).unwrap();
        let outer = outside.path().join("outer");
        let inner = outer.join("inner");
        let gone = inner.join("Gone");
        fs::create_dir_all(&gone).unwrap();
        let alias = workspace.join("alias");
        std::os::unix::fs::symlink(&outer, &alias).unwrap();

        let file = gone.join("A.bsl");
        fs::write(&file, "Процедура ЧерезАлиас()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, rejected) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            &[alias.clone(), inner.clone()],
        );
        assert!(rejected.is_empty(), "both roots register: {rejected:?}");
        engine.set_workspace_roots(roots);

        let lived_under =
            engine.workspace_file_key(&file).expect("a live file attributes to its own root");
        engine.store().upsert_file(&lived_under.root_id, &lived_under.path, b"h", "code").unwrap();
        assert_eq!(engine.file_count().unwrap(), 1);

        fs::remove_dir_all(&gone).unwrap();
        let removed = engine.remove_vanished_under(&[alias.join("inner/Gone")]).unwrap();

        assert_eq!(removed, 1, "the subtree is found through the alias");
        assert_eq!(
            engine.file_count().unwrap(),
            0,
            "the row of the root the files lived under is the one cleared",
        );
    }

    /// A workspace removal marks the path dirty in the in-memory overlay cache, so a
    /// cached overlay entry for the deleted file stops serving stale hits on the next
    /// query's refresh.
    #[test]
    fn remove_workspace_path_drops_the_cached_overlay_entry() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("Ext.bsl");
        fs::write(&file, "Процедура Живая()\nКонецПроцедуры").unwrap();

        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.prime_workspace_overlay().unwrap();

        // Edit the file so the overlay caches an entry for it, then confirm it serves.
        fs::write(&file, "Процедура ЖиваяПравка()\nКонецПроцедуры").unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        assert_eq!(
            engine.text_search("ЖиваяПравка", 10, Some("code")).unwrap().len(),
            1,
            "the edited file is served from the overlay cache",
        );

        // Delete the file and drive the removal branch.
        fs::remove_file(&file).unwrap();
        assert!(engine.remove_workspace_path(&file).unwrap());

        // The removal marked the path dirty; the next query's overlay refresh sees it gone
        // and drops the cached entry, so the stale hit disappears.
        assert!(
            engine.text_search("ЖиваяПравка", 10, Some("code")).unwrap().is_empty(),
            "the removed file no longer serves a stale overlay hit",
        );
    }

    /// A workspace removal evicts exactly the deleted chunks' vectors from the live index
    /// incrementally — it does NOT reload every embedding and rebuild the index. The live
    /// index keeps its count (a tombstone); a full reload would have shrunk it to the one
    /// surviving vector.
    #[test]
    fn remove_workspace_path_evicts_vectors_incrementally_without_full_reload() {
        use crate::embedder::EmbedderConfig;
        use crate::{Chunk, ChunkKind, Store};

        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("bsl-search.db");
        let chunk = |name: &str| Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec![],
            line_start: 0,
            line_end: 1,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        };
        let vec_a = vec![1.0f32, 0.0, 0.0];
        let vec_b = vec![0.0f32, 1.0, 0.0];
        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "a.bsl",
                    b"ha",
                    &[chunk("Альфа")],
                    Some(std::slice::from_ref(&vec_a)),
                )
                .unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "b.bsl",
                    b"hb",
                    &[chunk("Бета")],
                    Some(std::slice::from_ref(&vec_b)),
                )
                .unwrap();
        }

        let config = crate::SearchConfig {
            embedder: EmbedderConfig {
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "test-model".to_owned(),
                dim: Some(3),
                api_key: None,
                provider: None,
                ..Default::default()
            },
            execution: crate::EmbeddingExecutionPolicy::default(),
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();
        engine.set_workspace_root(dir.path());
        assert_eq!(engine.index.len(), 2, "both vectors load at construction");

        assert!(engine.remove_workspace_path(dir.path().join("a.bsl")).unwrap());

        // Incremental eviction keeps the live count (tombstone); a full reload would have
        // rebuilt the index to exactly the one surviving vector.
        assert_eq!(
            engine.index.len(),
            2,
            "removal evicts incrementally; it does not reload every embedding",
        );
        // The evicted vector no longer answers even its own query; the survivor still does.
        let hits_a = engine.search_with_embedding(&vec_a, 5, None).unwrap();
        assert!(
            hits_a.iter().all(|h| h.symbol_name != "Альфа"),
            "the removed file's vector is gone from the live index: {hits_a:?}",
        );
        let hits_b = engine.search_with_embedding(&vec_b, 5, None).unwrap();
        assert_eq!(hits_b.first().map(|h| h.symbol_name.as_str()), Some("Бета"));
    }

    /// A `.bsl`-spelled link resolving to a non-source target keeps its key under the WALKED
    /// spelling: a key under the target's root is forbidden to exist (the walk drops such
    /// files), and the walked key is the only one the file could have been indexed under — the
    /// one a removal must reach.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_non_source_target_keys_by_its_walked_spelling() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let target = extension.join("Target.txt");
        fs::write(&target, "не исходник").unwrap();
        let alias = configuration.join("Alias.bsl");
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        engine.set_workspace_roots(roots);
        let key = engine.workspace_file_key(&alias).expect("the walked spelling is a .bsl");
        assert_eq!(
            (key.root_id.as_str(), key.path.as_str()),
            (crate::CONFIGURATION_ROOT_ID, "Alias.bsl"),
            "attribution must not follow the non-source target into its root"
        );
    }

    /// Walked-spelling attribution must rank the DECLARED roots: for a root declared through a
    /// link, the walked path also lies under the enclosing root's canonical spelling, and a
    /// canonical-ranked lookup would hand the key to the wrong root — missing the row the
    /// removal must reach.
    #[cfg(unix)]
    #[test]
    fn a_non_source_target_under_a_linked_root_keys_by_the_declared_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        fs::create_dir_all(&configuration).unwrap();
        let real_ext = outside.path().join("ext");
        fs::create_dir_all(&real_ext).unwrap();
        let ext_link = configuration.join("ext");
        std::os::unix::fs::symlink(&real_ext, &ext_link).unwrap();
        let source = outside.path().join("Source.bsl");
        fs::write(&source, "Процедура Настоящая()\nКонецПроцедуры").unwrap();
        let alias = real_ext.join("Alias.bsl");
        std::os::unix::fs::symlink(&source, &alias).unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            std::slice::from_ref(&ext_link),
        );
        engine.set_workspace_roots(roots);
        let walked_alias = ext_link.join("Alias.bsl");
        let old_key = engine.workspace_file_key(&walked_alias).unwrap();
        engine.store().upsert_file(&old_key.root_id, &old_key.path, b"h", "code").unwrap();

        let foreign = outside.path().join("Foreign.txt");
        fs::write(&foreign, "не исходник").unwrap();
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&foreign, &alias).unwrap();
        assert!(engine.remove_workspace_path(&walked_alias).unwrap());
        assert_eq!(
            engine.file_count().unwrap(),
            0,
            "the removal must reach the key the file was indexed under"
        );
    }

    /// A directory spelled `.bsl` must not pass for a source target: extension-only role
    /// classification would attribute the key to the DIRECTORY'S root, and the stale row under
    /// the walked key would never be reached.
    #[cfg(unix)]
    #[test]
    fn a_directory_target_spelled_bsl_keys_by_the_walked_spelling() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let source = outside.path().join("Source.bsl");
        fs::write(&source, "Процедура Настоящая()\nКонецПроцедуры").unwrap();
        let alias = configuration.join("Alias.bsl");
        std::os::unix::fs::symlink(&source, &alias).unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        engine.set_workspace_roots(roots);
        let old_key = engine.workspace_file_key(&alias).unwrap();
        engine.store().upsert_file(&old_key.root_id, &old_key.path, b"h", "code").unwrap();

        fs::create_dir(extension.join("Target.bsl")).unwrap();
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(extension.join("Target.bsl"), &alias).unwrap();
        assert!(engine.remove_workspace_path(&alias).unwrap());
        assert_eq!(
            engine.file_count().unwrap(),
            0,
            "a live directory target is not a source; the walked key owns the row"
        );
    }

    /// A removed directory can be the DECLARED spelling of a root while every key the root
    /// holds is spelled from its canonical target — and the roots registered under that
    /// target carry spellings the removed path never matches. Attribution alone answers
    /// nothing there: the walk spelled those keys through the link that is now gone, so the
    /// roots under the target are read from the table, which captured it while it still
    /// resolved (github#190). The candidates stay gated by the absence proof.
    #[test]
    fn a_removed_alias_spelling_reaches_roots_under_its_vanished_target() {
        let base = stdx::test_temp::tempdir().unwrap();
        let workspace = base.path().join("w");
        let alias = workspace.join("alias");
        let target = base.path().join("outside").join("outer");
        let inner = target.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let module = inner.join("A.bsl");
        fs::write(&module, "Процедура Внутренняя()\nКонецПроцедуры").unwrap();

        let roots = crate::WorkspaceRoots::with_stated_spellings(
            &workspace,
            vec![
                ("cfe/alias".to_owned(), alias.clone(), target.clone()),
                ("cfe/inner".to_owned(), inner.clone(), inner.clone()),
            ],
        );
        let key = FileKey::new("cfe/inner", "A.bsl");
        let carriers = crate::key_carriers::CarrierKeys {
            store_rows: [key.clone()].into_iter().collect(),
            ..Default::default()
        };

        assert!(
            super::vanished_keys_in(&roots, &carriers, std::slice::from_ref(&alias)).is_empty(),
            "a live file is not a removal, however the candidates were widened",
        );
        fs::remove_file(&module).unwrap();
        assert_eq!(
            super::vanished_keys_in(&roots, &carriers, std::slice::from_ref(&alias)),
            vec![key],
            "the nested root's key belongs to the removed tree",
        );
    }

    /// The same repair when the removal names a path INSIDE the alias root rather than the
    /// root itself: the spelling is still followed to the target, and the roots registered
    /// under it are the ones whose keys the removal has to reach (github#190).
    #[test]
    fn a_removal_inside_an_alias_spelling_still_reaches_its_target() {
        let base = stdx::test_temp::tempdir().unwrap();
        let workspace = base.path().join("w");
        let alias = workspace.join("alias");
        let target = base.path().join("outside").join("outer");
        let inner = target.join("inner");
        fs::create_dir_all(&inner).unwrap();
        let module = inner.join("A.bsl");
        fs::write(&module, "Процедура Внутренняя()\nКонецПроцедуры").unwrap();

        let roots = crate::WorkspaceRoots::with_stated_spellings(
            &workspace,
            vec![
                ("cfe/alias".to_owned(), alias.clone(), target.clone()),
                ("cfe/inner".to_owned(), inner.clone(), inner.clone()),
            ],
        );
        let key = FileKey::new("cfe/inner", "A.bsl");
        let carriers = crate::key_carriers::CarrierKeys {
            store_rows: [key.clone()].into_iter().collect(),
            ..Default::default()
        };

        fs::remove_file(&module).unwrap();
        assert_eq!(
            super::vanished_keys_in(&roots, &carriers, &[alias.join("inner")]),
            vec![key],
            "a removed path inside the declared spelling still names the target's roots",
        );
    }

    /// The journal fixture: a configuration root and an extension root, and a file the walk
    /// reached through a link spelled inside the configuration. `link` is the spelling a drain
    /// delivers; `target` is where the file physically lives.
    fn link_spelling_journal_fixture(
    ) -> (tempfile::TempDir, tempfile::TempDir, SearchEngine, PathBuf, PathBuf) {
        let workspace_dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = workspace_dir.path().to_path_buf();
        let configuration = workspace.join("cf");
        let extension = outside.path().join("ext");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let target = extension.join("Module.bsl");
        fs::write(&target, "Процедура Ссылочная()\nКонецПроцедуры").unwrap();
        let link = configuration.join("ExtLink").join("Module.bsl");

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let roots = crate::WorkspaceRoots::with_stated_spellings(
            &workspace,
            vec![
                (crate::CONFIGURATION_ROOT_ID.to_owned(), configuration.clone(), configuration),
                ("ext".to_owned(), extension.clone(), extension),
            ],
        );
        engine.initialize_workspace_roots(roots).unwrap();
        (workspace_dir, outside, engine, link, target)
    }

    /// Deleting a file that was reached through a link spelled inside the configuration must
    /// take the EXTENSION's key — the spelling names it — and leave the configuration's key
    /// space untouched: no wrong-key hiding, no wrong-key mark, no row (github#192, topology A).
    #[test]
    fn a_removed_link_spelling_takes_the_key_the_walk_recorded() {
        let (_workspace_dir, _outside, mut engine, link, target) = link_spelling_journal_fixture();
        let key = FileKey::new("ext", "Module.bsl");
        engine.store().upsert_file(&key.root_id, &key.path, b"h", "code").unwrap();
        engine.record_workspace_spellings(&key, &[link.as_path(), target.as_path()]).unwrap();

        // The removal arrives as the link spelling, with the target already gone.
        fs::remove_file(&target).unwrap();
        assert!(engine.remove_workspace_path(&link).unwrap());

        assert_eq!(
            engine.store().all_files_in_collection("code").unwrap().len(),
            0,
            "the extension's row is what the spelling named",
        );
        assert!(
            engine
                .workspace_overlay_dirty_paths()
                .unwrap()
                .iter()
                .all(|dirty| dirty.root_id == "ext"),
            "attribution rerun would have marked a configuration key nobody indexed",
        );
        assert_eq!(engine.workspace_overlay_stats().unwrap().unwrap().hidden_paths, 0);
    }

    /// Removing only the link while the file behind it lives must take NOTHING with it: the
    /// journal answer is gated by the absence proof, so neither the point channel nor the
    /// subtree channel may strand the live file's row (github#192, topology B).
    #[test]
    fn a_removed_link_whose_target_lives_takes_nothing() {
        let (_workspace_dir, _outside, mut engine, link, target) = link_spelling_journal_fixture();
        let key = FileKey::new("ext", "Module.bsl");
        engine.store().upsert_file(&key.root_id, &key.path, b"h", "code").unwrap();
        engine.record_workspace_spellings(&key, &[link.as_path(), target.as_path()]).unwrap();

        assert!(engine.remove_workspace_path(&link).unwrap());
        assert!(
            engine.store().file_hash(&key.root_id, &key.path).unwrap().is_some(),
            "a live target keeps answering search",
        );
        assert_eq!(
            engine.remove_vanished_under(std::slice::from_ref(&link)).unwrap(),
            0,
            "and the subtree channel takes it no more than the point one",
        );
        assert!(engine.workspace_overlay_dirty_paths().unwrap().is_empty());
    }

    /// The batch materializer's journal answer [`CarrierSnapshot::removal_keys`]: a removed
    /// link spelling names the extension's key once the target is gone, and the same answer is
    /// withheld while the target lives (github#192).
    #[test]
    fn snapshot_removal_keys_answer_from_the_journal() {
        let (_workspace_dir, _outside, engine, link, target) = link_spelling_journal_fixture();
        let key = FileKey::new("ext", "Module.bsl");
        engine.store().upsert_file(&key.root_id, &key.path, b"h", "code").unwrap();
        engine.record_workspace_spellings(&key, &[link.as_path(), target.as_path()]).unwrap();
        let reader = crate::Store::open_reader(engine.store().db_path()).unwrap();
        let snapshot = engine.capture_carriers().unwrap().complete(&reader).unwrap();

        assert!(
            snapshot.removal_keys(&reader, std::slice::from_ref(&link), &[]).unwrap().is_empty(),
            "a live target is not a removal, whatever the spelling says",
        );
        fs::remove_file(&target).unwrap();
        assert_eq!(
            snapshot.removal_keys(&reader, std::slice::from_ref(&link), &[]).unwrap(),
            vec![key],
            "the spelling names the key the walk recorded",
        );
    }

    /// The journal is durable: an engine reopened on the same store without ever walking
    /// resolves the same removal (github#192, invariant 4).
    #[test]
    fn the_journal_resolves_a_removal_after_a_restart_without_a_walk() {
        let workspace_dir = stdx::test_temp::tempdir().unwrap();
        let outside = stdx::test_temp::tempdir().unwrap();
        let workspace = workspace_dir.path().to_path_buf();
        let configuration = workspace.join("cf");
        let extension = outside.path().join("ext");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let target = extension.join("Module.bsl");
        fs::write(&target, "Процедура Ссылочная()\nКонецПроцедуры").unwrap();
        let link = configuration.join("ExtLink").join("Module.bsl");
        let db = workspace.join("bsl-search.db");
        let key = FileKey::new("ext", "Module.bsl");
        {
            let engine = SearchEngine::fts_only(&db).unwrap();
            engine.store().upsert_file(&key.root_id, &key.path, b"h", "code").unwrap();
            engine.record_workspace_spellings(&key, &[link.as_path(), target.as_path()]).unwrap();
        }

        fs::remove_file(&target).unwrap();
        let mut engine = SearchEngine::fts_only(&db).unwrap();
        let roots = crate::WorkspaceRoots::with_stated_spellings(
            &workspace,
            vec![
                (crate::CONFIGURATION_ROOT_ID.to_owned(), configuration.clone(), configuration),
                ("ext".to_owned(), extension.clone(), extension),
            ],
        );
        engine.initialize_workspace_roots(roots).unwrap();
        assert!(engine.remove_workspace_path(&link).unwrap());
        assert_eq!(
            engine.store().all_files_in_collection("code").unwrap().len(),
            0,
            "the pair outlives the process that recorded it",
        );
    }

    /// A store created before the journal existed is populated again by the ordinary write
    /// paths after the update — the table being recreated empty is not the end of it
    /// (github#192, invariant 5).
    #[test]
    fn a_store_that_predates_the_journal_is_populated_again_by_the_next_write() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура Точка()\nКонецПроцедуры").unwrap();
        let db = workspace.join("bsl-search.db");
        {
            let engine = SearchEngine::fts_only(&db).unwrap();
            let saboteur = rusqlite::Connection::open(&db).unwrap();
            saboteur.execute_batch("DROP TABLE path_spellings").unwrap();
            drop(saboteur);
            drop(engine);
        }

        let mut engine = SearchEngine::fts_only(&db).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.initialize_workspace_roots(roots).unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        assert!(
            engine.store().path_spelling_key(&file.to_string_lossy(), "code").unwrap().is_some(),
            "the update must not leave the journal empty",
        );
    }

    /// The boot ingest is one of the index-write paths and records what it walked: a removal
    /// arriving as the file's own spelling finds its key (github#192, population).
    #[test]
    fn the_boot_ingest_records_the_files_spellings() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура Первая()\nКонецПроцедуры").unwrap();
        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.initialize_workspace_roots(roots).unwrap();

        engine.index_directory_fts(workspace).unwrap();

        assert_eq!(
            engine.store().path_spelling_key(&file.to_string_lossy(), "code").unwrap(),
            Some(FileKey::configuration("A.bsl")),
        );
    }

    /// A point mark is an index write too, so the spelling it arrived as is recorded beside
    /// the key (github#192, population).
    #[test]
    fn a_point_mark_records_the_spelling_it_arrived_as() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура Точка()\nКонецПроцедуры").unwrap();
        let engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        let mut engine = engine;
        engine.initialize_workspace_roots(roots).unwrap();

        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        assert_eq!(
            engine.store().path_spelling_key(&file.to_string_lossy(), "code").unwrap(),
            Some(FileKey::configuration("A.bsl")),
        );
    }

    /// A cold overlay refresh scans the tree, and that scan populates the journal like every
    /// other walk (github#192, population).
    #[test]
    fn a_cold_overlay_refresh_records_the_scanned_spellings() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура Оверлейная()\nКонецПроцедуры").unwrap();
        let engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        let mut engine = engine;
        engine.initialize_workspace_roots(roots).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();

        engine.refresh_workspace_overlay_snapshot(true).unwrap();

        assert_eq!(
            engine.store().path_spelling_key(&file.to_string_lossy(), "code").unwrap(),
            Some(FileKey::configuration("A.bsl")),
        );
    }

    /// A deletion PROVEN by the removal channel must drop the cached overlay entry even when
    /// the whole root vanished with the file: the point refresh would read the dead root as
    /// "unreachable, retry" and leave a ghost entry serving hits forever.
    #[test]
    fn removing_a_file_under_a_vanished_root_drops_its_overlay_entry() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        fs::create_dir_all(&configuration).unwrap();
        fs::write(configuration.join("A.bsl"), "Процедура Локальная()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, &configuration, &[]);
        engine.set_workspace_roots(roots);
        engine.prime_workspace_overlay().unwrap();
        assert_eq!(engine.text_search("Локальная", 10, Some("code")).unwrap().len(), 1);

        fs::rename(&configuration, workspace.join("cf.saved")).unwrap();
        engine.remove_workspace_path(configuration.join("A.bsl")).unwrap();
        let hits = engine.text_search("Локальная", 10, Some("code")).unwrap();
        assert!(hits.is_empty(), "a proven removal must not leave a ghost entry: {hits:?}");
    }

    /// The proven-removal channel must retract the persisted fingerprint row too: the dirty
    /// mark dies with the process, and a namesake recreated at the same `(len, mtime,
    /// canonical)` would inherit the dead file's "verified" claim across a restart.
    #[test]
    fn a_proven_removal_retracts_the_fingerprint_row() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("A.bsl");
        fs::write(&file, "Процедура Локальная()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.set_workspace_roots(roots);
        engine.prime_workspace_overlay().unwrap();
        let key = engine.workspace_file_key(&file).unwrap();
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "",
                &HashMap::from([(
                    key.clone(),
                    crate::store::PersistedFingerprint {
                        file_size: 1,
                        file_mtime_secs: 2,
                        file_mtime_nanos: 3,
                        content_fingerprint: "fp".to_owned(),
                        canonical: "/spelled".to_owned(),
                    },
                )]),
            )
            .unwrap();

        fs::remove_file(&file).unwrap();
        engine.remove_workspace_path(&file).unwrap();
        assert!(
            !engine
                .store()
                .load_overlay_fingerprint_cache("")
                .unwrap_or(None)
                .unwrap_or_default()
                .contains_key(&key),
            "the dead file's row must not vouch for a future namesake"
        );
    }

    /// A symlink spelled `.bsl` whose target is not a BSL source is not a source
    /// file: the graph walk drops it because the roles of the two spellings
    /// disagree, and the overlay must agree with that universe.
    #[cfg(unix)]
    #[test]
    fn probe_a_symlink_to_a_non_bsl_target_is_not_indexed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        let target = extension.join("Target.txt");
        fs::write(&target, "Процедура ТолькоЧерезСсылку()\nКонецПроцедуры").unwrap();
        let alias = configuration.join("Alias.bsl");
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(
            workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        engine.set_workspace_roots(roots);
        engine.prime_workspace_overlay().unwrap();
        let before = engine.text_search("ТолькоЧерезСсылку", 10, Some("code")).unwrap();
        assert!(before.is_empty(), "a .txt is not a BSL source file: {before:?}");
    }

    /// End-to-end through a REAL walk: a subtree that loses read permission
    /// makes the scan unclean, and the indexed file inside it survives instead
    /// of being read as deleted. The policy and the walker are each tested on
    /// their own; this leg catches the adapter between them dropping a counter.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_subtree_does_not_erase_its_indexed_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let closed = workspace.join("closed");
        fs::create_dir(&closed).unwrap();
        fs::write(closed.join("Hidden.bsl"), "Процедура ЗаЗакрытымКаталогом()\nКонецПроцедуры")
            .unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.set_workspace_roots(roots);
        engine.prime_workspace_overlay().unwrap();
        let hits = engine.text_search("ЗаЗакрытымКаталогом", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1, "the file is indexed while readable");

        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            // Running as root: permissions cannot make the subtree unreadable.
            fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let rescan = engine.prime_workspace_overlay();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        rescan.unwrap();

        let hits = engine.text_search("ЗаЗакрытымКаталогом", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1, "an unreadable subtree is not evidence of deletion");
        assert!(
            engine.workspace_overlay_needs_full_rescan().unwrap(),
            "the unclean prime leaves the overlay waiting for a clean rescan"
        );
    }

    /// A cold overlay prime is exactly one walk of the workspace, and an
    /// initialized watcher-mode engine performs none: the walk count is the
    /// observable proving every overlay pass shares the one common scan instead
    /// of a private traversal with its own symlink and error policy.
    #[test]
    fn a_cold_prime_walks_the_workspace_exactly_once() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        fs::write(workspace.join("M.bsl"), "Процедура Раз()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&workspace.join("bsl-search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(workspace, workspace, &[]);
        engine.set_workspace_roots(roots);

        let before = project_model::source_set::scans_performed_on_thread();
        engine.prime_workspace_overlay().unwrap();
        let walked = project_model::source_set::scans_performed_on_thread() - before;
        assert_eq!(walked, 1, "one cold prime is one walk");

        engine.enable_workspace_watcher_mode();
        let before = project_model::source_set::scans_performed_on_thread();
        engine.prime_workspace_overlay().unwrap();
        let walked = project_model::source_set::scans_performed_on_thread() - before;
        assert_eq!(walked, 0, "an initialized watcher-mode cache must not rescan");
    }

    /// The removal's retry obligation (the dirty mark) must be set BEFORE the fallible store
    /// operations: an early failure would otherwise leave no signal anywhere while the rows
    /// still tell the old story.
    #[test]
    fn a_failed_removal_still_leaves_the_retry_mark() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .sync_indexed_documents_in_collection(
                "code",
                &[IndexedDocument {
                    collection: "code".to_owned(),
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    path: "Removed.bsl".to_owned(),
                    symbol_name: "П".to_owned(),
                    kind: "procedure".to_owned(),
                    line_start: 0,
                    line_end: 1,
                    text: "Процедура П()\nКонецПроцедуры".to_owned(),
                    content_hash: "h".to_owned(),
                    graph_context: None,
                    source_span: None,
                }],
                None,
            )
            .unwrap();

        let saboteur = rusqlite::Connection::open(&db_path).unwrap();
        // The fallible store step before the row goes needs a row to fail on.
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "snap",
                &HashMap::from([(
                    FileKey::configuration("Removed.bsl"),
                    crate::store::PersistedFingerprint {
                        file_size: 1,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: "Removed.bsl".to_owned(),
                    },
                )]),
            )
            .unwrap();
        saboteur
            .execute_batch(
                "CREATE TRIGGER deny_fingerprint BEFORE DELETE ON overlay_fingerprint_cache \
                 BEGIN SELECT RAISE(FAIL, 'deny'); END;",
            )
            .unwrap();
        let result = engine.remove_workspace_path(workspace.join("Removed.bsl"));
        assert!(result.is_err(), "the denied retraction surfaces as an error");
        assert!(
            engine
                .workspace_overlay_dirty_paths_snapshot()
                .unwrap()
                .contains_key(&FileKey::configuration("Removed.bsl")),
            "the retry mark was set before the store failed"
        );
    }

    /// An INHERITED manifest (a warm-cache left by a Postgres period) is not baseline
    /// evidence for a LOCAL engine: a removal must not hide anything on its account.
    #[test]
    fn a_local_removal_ignores_an_inherited_manifest() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("Removed.bsl");
        let content = "Процедура П()\nКонецПроцедуры";
        fs::write(&file, content).unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "stale-snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "Removed.bsl".to_owned(),
                    file_fingerprint: crate::workspace_overlay::fingerprint_content(
                        content,
                        "Removed.bsl",
                    ),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();

        fs::remove_file(&file).unwrap();
        assert!(engine.remove_workspace_path(workspace.join("Removed.bsl")).unwrap());
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.deleted_files, 0, "an inherited manifest proves no baseline copy to hide");
    }

    /// A LOCAL engine's dirty-path refresh reads its edits against the local store rows, not
    /// against an inherited manifest: an edit that happens to equal the STALE manifest
    /// fingerprint must still become an overlay entry.
    #[test]
    fn a_local_point_refresh_ignores_an_inherited_manifest() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let file = workspace.join("CommonModule.bsl");
        let local = "Процедура Локальная()\nКонецПроцедуры";
        let edited = "Процедура Правка()\nКонецПроцедуры";
        fs::write(&file, local).unwrap();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.prime_workspace_overlay().unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "stale-snap".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "CommonModule.bsl".to_owned(),
                    file_fingerprint: crate::workspace_overlay::fingerprint_content(
                        edited,
                        "CommonModule.bsl",
                    ),
                    document_count: 1,
                    file_object_id: "obj-1".to_owned(),
                }],
            })
            .unwrap();

        fs::write(&file, edited).unwrap();
        assert!(engine.mark_workspace_path_dirty(&file).unwrap());
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(
            stats.overlay_files, 1,
            "the edit differs from the LOCAL baseline and must serve as an overlay entry \
             even though it equals the stale manifest fingerprint"
        );
    }

    /// Declaring the local mode clears inherited fingerprint rows: they claim "verified
    /// against the manifest", and the raw mode can neither honour nor refresh that claim —
    /// a same-stat edit during the local period would be suppressed by the row after a
    /// switch back to the remote mode.
    #[test]
    fn declaring_the_local_mode_clears_inherited_fingerprint_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let db_path = workspace.join("bsl-search.db");
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        engine
            .store()
            .save_overlay_fingerprint_cache(
                "snap-1",
                &HashMap::from([(
                    FileKey::configuration("A.bsl"),
                    crate::store::PersistedFingerprint {
                        file_size: 1,
                        file_mtime_secs: 1,
                        file_mtime_nanos: 0,
                        content_fingerprint: "fp".to_owned(),
                        canonical: String::new(),
                    },
                )]),
            )
            .unwrap();

        engine.set_serves_external_baseline(false).unwrap();
        let rows = engine
            .store()
            .load_overlay_fingerprint_cache("snap-1")
            .unwrap_or(None)
            .unwrap_or_default();
        assert!(rows.is_empty(), "the local mode owns no manifest-verified rows");
    }
    /// A warm root must not be walked when only the cold ones need ingesting: the per-root skip
    /// exists to keep a restart cheap, and walking everything and filtering afterwards spends
    /// exactly what it was meant to save. Attribution still consults the whole table, so a file
    /// found under one root but owned by another keeps its owner's key.
    #[test]
    fn a_subset_walk_visits_only_the_roots_it_was_given() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = dir.path().join("outside-ext");
        fs::create_dir_all(&configuration).unwrap();
        fs::create_dir_all(&extension).unwrap();
        fs::write(configuration.join("Тёплый.bsl"), "Процедура Первая()\nКонецПроцедуры").unwrap();
        fs::write(extension.join("Холодный.bsl"), "Процедура Вторая()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        );
        engine.set_workspace_roots(roots);

        let all = engine.boot_ingest_files(&configuration);
        assert_eq!(all.len(), 2, "the full walk covers both roots: {all:?}");

        let cold_only = engine.boot_ingest_files_over(
            std::path::Path::new(""),
            Some(std::slice::from_ref(&extension)),
        );
        let names: Vec<String> = cold_only.iter().map(|(key, _)| key.path.clone()).collect();
        assert_eq!(names, vec!["Холодный.bsl".to_owned()], "only the given root is walked");
    }
    /// A relative path handed to the engine is spelled against the CONFIGURATION root — that is
    /// how every stored path with the reserved id is spelled, and what callers strip before
    /// handing one over (the graph bridge strips the configuration prefix). Resolving it against
    /// the table's workspace instead points one directory too high whenever the configuration
    /// sits in a subdirectory, and the key is then silently not found: the mark is dropped and
    /// the stale graph context is served on.
    #[test]
    fn a_relative_path_is_spelled_against_the_configuration_root() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("src").join("cf");
        let module = configuration.join("CommonModules").join("Б").join("Ext");
        fs::create_dir_all(&module).unwrap();
        fs::write(module.join("Module.bsl"), "Процедура Первая()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(&workspace, &configuration, &[]);
        engine.set_workspace_roots(roots);
        engine.index_directory_fts(&configuration).unwrap();
        assert_eq!(engine.file_count().unwrap(), 1, "the fixture indexes the module");

        let marked = engine
            .mark_workspace_path_context_dirty("CommonModules/Б/Ext/Module.bsl")
            .expect("marking a workspace path is not an error");
        assert!(marked, "a configuration-relative path resolves to its stored key");
    }

    /// A context mark re-renders a stored context and indexes nothing, so it must not move a
    /// spelling's journal record to whatever the spelling attributes to now: the record names
    /// the key the file was indexed under, and a later removal of that spelling has to find it.
    #[test]
    fn a_context_mark_leaves_the_spelling_journal_alone() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let module = configuration.join("CommonModules").join("Б").join("Ext").join("Module.bsl");
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::write(&module, "Процедура Первая()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(&workspace, &configuration, &[]);
        engine.initialize_workspace_roots(roots).unwrap();
        let indexed = FileKey::new("ext", "CommonModules/Б/Ext/Module.bsl");
        let spelling = module.to_string_lossy().into_owned();
        engine.store().record_path_spelling(&spelling, &indexed, "code").unwrap();

        assert!(engine.mark_workspace_path_context_dirty(&module).unwrap());
        assert_eq!(
            engine.store().path_spelling_key(&spelling, "code").unwrap(),
            Some(indexed),
            "a context mark is not an index write and keeps the recorded key",
        );
    }

    /// A key names a regular file, so a directory standing at its path is no evidence the
    /// file lives: the walk would never index it, and the journal's answer must not be
    /// withheld over it.
    #[test]
    fn a_directory_in_place_of_an_indexed_file_proves_the_file_gone() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let module = configuration.join("CommonModules").join("Б").join("Ext").join("Module.bsl");
        fs::create_dir_all(module.parent().unwrap()).unwrap();
        fs::write(&module, "Процедура Первая()\nКонецПроцедуры").unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (roots, _) = crate::WorkspaceRoots::build(&workspace, &configuration, &[]);
        engine.initialize_workspace_roots(roots).unwrap();
        let key = FileKey::new(crate::CONFIGURATION_ROOT_ID, "CommonModules/Б/Ext/Module.bsl");
        engine.store().upsert_file(&key.root_id, &key.path, b"h", "code").unwrap();
        engine.record_workspace_spellings(&key, &[module.as_path()]).unwrap();

        fs::remove_file(&module).unwrap();
        fs::create_dir(&module).unwrap();
        assert!(engine.remove_workspace_path(&module).unwrap());
        assert_eq!(
            engine.store().file_hash(&key.root_id, &key.path).unwrap(),
            None,
            "a directory where the file stood does not keep the file's row alive",
        );
    }

    fn write_transition_module(root: &std::path::Path, procedure: &str) {
        let path = root.join("CommonModules/Один/Ext/Module.bsl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, format!("Процедура {procedure}() Экспорт\nКонецПроцедуры")).unwrap();
    }

    #[test]
    fn live_root_transition_adds_and_removes_an_extension_with_a_namesake_path() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let configuration_only = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(configuration_only.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();

        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();
        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied { added: 1, .. }
        ));
        let extension_hits = engine.text_search("Расширение", 10, Some("code")).unwrap();
        assert_eq!(extension_hits.len(), 1);
        assert_eq!(extension_hits[0].root_id, "cfe/one");
        assert_eq!(
            engine.text_search("Конфигурация", 10, Some("code")).unwrap().len(),
            1,
            "the same relative path in the stable configuration survives"
        );

        let plan =
            engine.workspace_roots_transition_seed(configuration_only).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();
        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied { removed: 1, .. }
        ));
        assert!(engine.text_search("Расширение", 10, Some("code")).unwrap().is_empty());
        assert_eq!(engine.file_count().unwrap(), 1);
    }

    #[test]
    fn invalid_utf8_in_a_stable_root_does_not_block_adding_an_extension() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Сохранена");
        write_transition_module(&extension, "Расширение");
        let stable_file = configuration.join("CommonModules/Один/Ext/Module.bsl");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        fs::write(&stable_file, [0xcf, 0xf0, 0xee, 0xf6]).unwrap();

        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied { rebuilt: 0, added: 1, .. }
        ));
        assert_eq!(engine.text_search("Сохранена", 10, Some("code")).unwrap().len(), 1);
        assert_eq!(engine.text_search("Расширение", 10, Some("code")).unwrap().len(), 1);
        assert_eq!(engine.workspace_overlay_unread_count().unwrap(), 1);
        assert!(engine
            .workspace_overlay_dirty_paths()
            .unwrap()
            .contains(&FileKey::configuration("CommonModules/Один/Ext/Module.bsl")));
    }

    #[test]
    fn unread_surviving_remote_overlay_entry_is_preserved() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "ЛокальнаяПравка");
        write_transition_module(&extension, "Расширение");
        let stable_file = configuration.join("CommonModules/Один/Ext/Module.bsl");
        let relative = "CommonModules/Один/Ext/Module.bsl";

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: None,
                files: vec![crate::BaselineManifestFile {
                    root_id: CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: relative.to_owned(),
                    file_fingerprint: "remote-version".to_owned(),
                    document_count: 1,
                    file_object_id: "obj".to_owned(),
                }],
            })
            .unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial).unwrap();
        engine.prime_workspace_overlay().unwrap();
        assert_eq!(engine.text_search("ЛокальнаяПравка", 10, Some("code")).unwrap().len(), 1);
        fs::write(&stable_file, [0xcf, 0xf0, 0xee, 0xf6]).unwrap();

        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert_eq!(engine.text_search("ЛокальнаяПравка", 10, Some("code")).unwrap().len(), 1);
        assert_eq!(engine.workspace_overlay_stats().unwrap().unwrap().overlay_files, 2);
        assert!(
            engine
                .workspace_overlay_cache
                .lock()
                .unwrap()
                .hidden_keys()
                .contains(&FileKey::configuration(relative)),
            "the preserved local entry must keep hiding its remote baseline twin"
        );
        assert_eq!(engine.workspace_overlay_unread_count().unwrap(), 1);
    }

    #[test]
    fn invalid_utf8_in_a_new_root_is_unread_not_deleted_and_later_heals() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        let extension_file = extension.join("Broken.bsl");
        fs::create_dir_all(&extension).unwrap();
        fs::write(&extension_file, [0xcf, 0xf0, 0xee, 0xf6]).unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied {
                added: 0,
                pending_overlay_embeddings: false,
                ..
            }
        ));
        let key = FileKey::new("cfe/one", "Broken.bsl");
        assert_eq!(engine.workspace_overlay_unread_count().unwrap(), 1);
        assert!(engine.workspace_overlay_dirty_paths().unwrap().contains(&key));

        fs::write(&extension_file, "Процедура Исцелена()\nКонецПроцедуры").unwrap();
        crate::point_refresh::point_refresh_for_test(&engine).expect("a dirty key to refresh");
        assert_eq!(engine.workspace_overlay_unread_count().unwrap(), 0);
        assert!(!engine.workspace_overlay_dirty_paths().unwrap().contains(&key));
        assert_eq!(engine.text_search("Исцелена", 10, Some("code")).unwrap().len(), 1);
    }

    #[test]
    fn unread_present_remote_baseline_is_not_hidden() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        fs::create_dir_all(&extension).unwrap();
        fs::write(extension.join("Broken.bsl"), [0xcf, 0xf0, 0xee, 0xf6]).unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap".to_owned(),
                snapshot_fingerprint: None,
                files: vec![crate::BaselineManifestFile {
                    root_id: "cfe/one".to_owned(),
                    collection: "code".to_owned(),
                    path: "Broken.bsl".to_owned(),
                    file_fingerprint: "baseline".to_owned(),
                    document_count: 1,
                    file_object_id: "obj".to_owned(),
                }],
            })
            .unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial).unwrap();
        engine.initialize_workspace_overlay_clean().unwrap();
        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.hidden_paths, 0);
        assert_eq!(stats.deleted_files, 0);
        assert_eq!(engine.workspace_overlay_unread_count().unwrap(), 1);
    }

    #[test]
    fn unread_file_becoming_readable_during_validation_supersedes_the_plan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        fs::create_dir_all(&extension).unwrap();
        let broken = extension.join("Broken.bsl");
        fs::write(&broken, [0xcf, 0xf0, 0xee, 0xf6]).unwrap();
        let engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        let mut engine = engine;
        engine.initialize_workspace_roots(initial).unwrap();
        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        fs::write(&broken, "Процедура Исцелена()\nКонецПроцедуры").unwrap();
        assert!(plan.revalidate().unwrap().is_none());
    }

    #[test]
    fn changing_the_configuration_directory_rebuilds_the_stable_empty_root_id() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let old_configuration = workspace.join("old-cf");
        let new_configuration = workspace.join("new-cf");
        write_transition_module(&old_configuration, "Старая");
        write_transition_module(&new_configuration, "Новая");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let old = crate::WorkspaceRoots::build(&workspace, &old_configuration, &[]).0;
        engine.initialize_workspace_roots(old).unwrap();
        engine.index_directory_fts(&old_configuration).unwrap();
        let next = crate::WorkspaceRoots::build(&workspace, &new_configuration, &[]).0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(engine.text_search("Старая", 10, Some("code")).unwrap().is_empty());
        let hits = engine.text_search("Новая", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].root_id, CONFIGURATION_ROOT_ID);
        assert_eq!(engine.configuration_root(), Some(new_configuration.as_path()));
    }

    /// github#277: a root declared through a link that is retargeted keeps its id, and the
    /// generation is re-stated explicitly before the transition is planned.
    ///
    /// The canonical spelling in the table is a fact about ONE generation: a rebuild after the
    /// link moved would mint the NEW target's id, because `root_id_for` draws the id from the
    /// canonical spelling. Feeding that table to a transition would drop every row of the old id
    /// and add a stranger in its place — the durability of a root id would not survive the root's
    /// own move. The rebind keeps the id's key space, not its bytes: content under the id is
    /// re-read.
    #[cfg(unix)]
    #[test]
    fn a_retargeted_root_transitions_under_the_same_id_and_re_reads_its_content() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let outside = stdx::test_temp::tempdir().unwrap();
        let configuration = workspace.join("cf");
        write_transition_module(&configuration, "Конфигурация");
        let first = outside.path().join("one");
        let second = outside.path().join("two");
        write_transition_module(&first, "СтараяЦель");
        write_transition_module(&second, "НоваяЦель");
        let link = workspace.join("ext");
        std::os::unix::fs::symlink(&first, &link).unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let (old, _) =
            crate::WorkspaceRoots::build(&workspace, &configuration, std::slice::from_ref(&link));
        let old_ids: Vec<String> = old.ids().map(str::to_owned).collect();
        let ext_id = old_ids
            .iter()
            .find(|id| id.as_str() != CONFIGURATION_ROOT_ID)
            .expect("the linked root is registered")
            .clone();
        engine.initialize_workspace_roots(old).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        assert_eq!(engine.text_search("СтараяЦель", 10, Some("code")).unwrap().len(), 1);

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();
        let (fresh, _) =
            crate::WorkspaceRoots::build(&workspace, &configuration, std::slice::from_ref(&link));
        assert!(
            !fresh.contains_id(&ext_id),
            "control: the rebuild alone mints the new target's id and orphans the old one",
        );

        // What the publish hook does before it compares and plans (state/embed.rs).
        let next = engine.workspace_roots().unwrap().inheriting_root_ids(&fresh);
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert_eq!(
            engine.workspace_roots().unwrap().ids().collect::<Vec<_>>(),
            old_ids.iter().map(String::as_str).collect::<Vec<_>>(),
            "the id did not change across the retarget",
        );
        assert!(engine.text_search("СтараяЦель", 10, Some("code")).unwrap().is_empty());
        let hits = engine.text_search("НоваяЦель", 10, Some("code")).unwrap();
        assert_eq!(hits.len(), 1, "the new target's module is indexed once");
        assert_eq!(hits[0].root_id, ext_id, "and re-read under the SAME id");
    }

    #[test]
    fn moving_workspace_roots_preserves_matching_chunks_and_vectors() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let old_workspace = dir.path().join("old");
        let new_workspace = dir.path().join("new");
        let old_configuration = old_workspace.join("cf");
        let new_configuration = new_workspace.join("cf");
        write_transition_module(&old_configuration, "Перенесена");
        write_transition_module(&new_configuration, "Перенесена");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let old_roots = crate::WorkspaceRoots::build(&old_workspace, &old_configuration, &[]).0;
        engine.initialize_workspace_roots(old_roots).unwrap();
        engine.index_directory_fts(&old_configuration).unwrap();

        let key = FileKey::configuration("CommonModules/Один/Ext/Module.bsl");
        let chunk_ids = engine.store().chunk_ids_for_file("code", &key.root_id, &key.path).unwrap();
        assert_eq!(chunk_ids.len(), 1);
        let embedding = vec![0.25_f32; 1024];
        engine.store().set_chunk_embeddings(&[(chunk_ids[0], embedding)]).unwrap();
        let (_, before) = engine.store().load_all_embeddings_with_generation(1024).unwrap();

        let new_roots = crate::WorkspaceRoots::build(&new_workspace, &new_configuration, &[]).0;
        let plan = engine.workspace_roots_transition_seed(new_roots).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied {
                removed: 0,
                rebuilt: 0,
                added: 0,
                pending_collection_embeddings: false,
                ..
            }
        ));
        let (_, after) = engine.store().load_all_embeddings_with_generation(1024).unwrap();
        assert_eq!(after, before, "a physical move must keep the stored vectors");
        assert_eq!(engine.vector_count(), 1, "the live vector index keeps the matching vector");
        assert_eq!(engine.configuration_root(), Some(new_configuration.as_path()));
        assert_eq!(engine.text_search("Перенесена", 10, Some("code")).unwrap().len(), 1);
    }

    /// Rebinding a root id to another directory keeps a readable file whose bytes match, but a
    /// file the new directory cannot read has no bytes to match: the old directory's rows for
    /// that key must not survive as its content.
    #[test]
    fn an_unreadable_file_in_a_rebound_root_drops_the_old_directory_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let old_configuration = workspace.join("old-cf");
        let new_configuration = workspace.join("new-cf");
        write_transition_module(&old_configuration, "СтараяВерсия");
        let relative = "CommonModules/Один/Ext/Module.bsl";
        fs::create_dir_all(new_configuration.join(relative).parent().unwrap()).unwrap();
        fs::write(new_configuration.join(relative), [0xcf, 0xf0, 0xee, 0xf6]).unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let old = crate::WorkspaceRoots::build(&workspace, &old_configuration, &[]).0;
        engine.initialize_workspace_roots(old).unwrap();
        engine.index_directory_fts(&old_configuration).unwrap();
        assert_eq!(engine.text_search("СтараяВерсия", 10, Some("code")).unwrap().len(), 1);

        let next = crate::WorkspaceRoots::build(&workspace, &new_configuration, &[]).0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(
            engine.text_search("СтараяВерсия", 10, Some("code")).unwrap().is_empty(),
            "the old directory's text must not stand in for an unreadable file",
        );
        assert_eq!(engine.configuration_root(), Some(new_configuration.as_path()));
    }

    /// Under an external baseline the stored file hash is the baseline's, not the overlay's. A
    /// local edit carried from the old directory must not survive a rebind to a directory whose
    /// file equals the baseline just because the bytes match the baseline hash.
    #[test]
    fn a_rebound_root_does_not_keep_an_overlay_edit_from_the_old_directory() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let edited_configuration = workspace.join("edited-cf");
        let baseline_configuration = workspace.join("baseline-cf");
        write_transition_module(&edited_configuration, "ЛокальнаяПравка");
        write_transition_module(&baseline_configuration, "Базовая");
        let relative = "CommonModules/Один/Ext/Module.bsl";
        let baseline_bytes = fs::read(baseline_configuration.join(relative)).unwrap();
        let baseline_text = String::from_utf8(baseline_bytes.clone()).unwrap();

        let db = dir.path().join("search.db");
        let mut engine = SearchEngine::fts_only(&db).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-1".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: relative.to_owned(),
                    file_fingerprint: crate::workspace_overlay::fingerprint_content(
                        &baseline_text,
                        relative,
                    ),
                    document_count: 1,
                    file_object_id: "obj-cf".to_owned(),
                }],
            })
            .unwrap();
        crate::Store::open(&db)
            .unwrap()
            .reindex_file_with_context(
                CONFIGURATION_ROOT_ID,
                relative,
                &crate::content_blake3(&baseline_bytes),
                &crate::Chunker::chunk(&baseline_text),
                None,
                None,
            )
            .unwrap();
        let edited = crate::WorkspaceRoots::build(&workspace, &edited_configuration, &[]).0;
        engine.initialize_workspace_roots(edited).unwrap();
        engine.prime_workspace_overlay().unwrap();
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 1, "the edit is carried by the overlay");
        assert_eq!(stats.hidden_paths, 1, "the edit hides its baseline twin");
        assert!(
            engine.store().file_hash(CONFIGURATION_ROOT_ID, relative).unwrap().is_some(),
            "the stored hash is still the baseline's",
        );

        let next = crate::WorkspaceRoots::build(&workspace, &baseline_configuration, &[]).0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 0, "the new directory's file equals the baseline");
        assert_eq!(stats.hidden_paths, 0, "the baseline is visible again");
    }

    #[test]
    fn an_incomplete_transition_scan_keeps_the_last_known_good_roots() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let missing_extension = workspace.join("missing-extension");
        write_transition_module(&configuration, "Конфигурация");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&missing_extension),
        )
        .0;

        assert!(engine.workspace_roots_transition_seed(next).unwrap().plan().is_err());
        assert_eq!(engine.workspace_roots(), Some(&initial));
    }

    #[test]
    fn a_file_change_between_plan_and_apply_supersedes_the_transition() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "До");
        let extension_file = extension.join("CommonModules/Один/Ext/Module.bsl");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        fs::write(&extension_file, "Процедура После()\nКонецПроцедуры").unwrap();

        assert!(
            plan.revalidate().unwrap().is_none(),
            "the changed bytes supersede the plan before the engine is borrowed"
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert!(engine.text_search("После", 10, Some("code")).unwrap().is_empty());
    }

    #[test]
    fn remote_overlay_transition_is_lexical_without_embedding_and_hides_removed_baseline() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "ЛокальнаяПравка");
        let relative = "CommonModules/Один/Ext/Module.bsl";

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-1".to_owned(),
                snapshot_fingerprint: Some("fp".to_owned()),
                files: vec![
                    crate::BaselineManifestFile {
                        root_id: CONFIGURATION_ROOT_ID.to_owned(),
                        collection: "code".to_owned(),
                        path: relative.to_owned(),
                        file_fingerprint: crate::workspace_overlay::fingerprint_content(
                            &fs::read_to_string(configuration.join(relative)).unwrap(),
                            relative,
                        ),
                        document_count: 1,
                        file_object_id: "obj-cf".to_owned(),
                    },
                    crate::BaselineManifestFile {
                        root_id: "cfe/one".to_owned(),
                        collection: "code".to_owned(),
                        path: relative.to_owned(),
                        file_fingerprint: "remote-version".to_owned(),
                        document_count: 1,
                        file_object_id: "obj-1".to_owned(),
                    },
                ],
            })
            .unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(both).unwrap().plan().unwrap();
        let outcome = engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();
        assert!(matches!(
            outcome,
            super::WorkspaceRootsTransitionOutcome::Applied {
                pending_overlay_embeddings: false,
                ..
            }
        ));
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 1);
        assert_eq!(stats.hidden_paths, 1, "the local replacement hides its baseline twin");

        let plan = engine.workspace_roots_transition_seed(initial).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();
        let stats = engine.workspace_overlay_stats().unwrap().unwrap();
        assert_eq!(stats.overlay_files, 0);
        assert_eq!(stats.deleted_files, 1, "the removed baseline key remains hidden");
    }

    #[test]
    fn a_store_failure_keeps_the_old_root_table_and_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        let saboteur = rusqlite::Connection::open(engine.db_path()).unwrap();
        saboteur
            .execute_batch(
                "CREATE TRIGGER deny_transition BEFORE INSERT ON files
                 WHEN NEW.root_id <> '' BEGIN SELECT RAISE(ABORT, 'denied'); END;",
            )
            .unwrap();

        assert!(engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .is_err());
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert_eq!(engine.file_count().unwrap(), 1);
        assert_eq!(engine.text_search("Конфигурация", 10, Some("code")).unwrap().len(), 1);
    }

    #[test]
    fn a_file_created_between_plan_and_apply_supersedes_the_transition() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        fs::write(extension.join("Created.bsl"), "Процедура Создана()\nКонецПроцедуры").unwrap();

        assert!(
            plan.revalidate().unwrap().is_none(),
            "the created key supersedes the plan before the engine is borrowed"
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
    }

    #[test]
    fn a_file_deleted_between_plan_and_apply_supersedes_the_transition() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");
        let extension_file = extension.join("CommonModules/Один/Ext/Module.bsl");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        fs::remove_file(extension_file).unwrap();

        assert!(
            plan.revalidate().unwrap().is_none(),
            "the deleted key supersedes the plan before the engine is borrowed"
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
    }

    #[test]
    fn a_removed_root_drops_a_dirty_only_key() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");
        let extension_file = extension.join("CommonModules/Один/Ext/Module.bsl");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let both = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        engine.initialize_workspace_roots(both).unwrap();
        engine.mark_workspace_path_dirty(&extension_file).unwrap();
        let obsolete = FileKey::new("cfe/one", "CommonModules/Один/Ext/Module.bsl");
        assert!(engine.workspace_overlay_dirty_paths().unwrap().contains(&obsolete));

        let configuration_only = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        let plan =
            engine.workspace_roots_transition_seed(configuration_only).unwrap().plan().unwrap();
        engine
            .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
            .unwrap();

        assert!(!engine.workspace_overlay_dirty_paths().unwrap().contains(&obsolete));
    }

    #[test]
    fn a_vector_candidate_failure_rolls_back_sql_and_keeps_the_live_index() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let vectors_before = engine.vector_count();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();

        crate::store::FORCE_WORKSPACE_TRANSITION_VECTOR_ERROR.with(|flag| flag.set(true));
        let result =
            engine.apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap());
        crate::store::FORCE_WORKSPACE_TRANSITION_VECTOR_ERROR.with(|flag| flag.set(false));

        assert!(result.is_err());
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert_eq!(engine.vector_count(), vectors_before);
        assert_eq!(engine.file_count().unwrap(), 1, "the inserted extension row was rolled back");
        assert!(engine.text_search("Расширение", 10, Some("code")).unwrap().is_empty());
    }

    /// The erased operation an `apply` receives. Named because the nested `dyn FnMut` is
    /// past the inline-complexity limit, and an `allow` would only silence the measure.
    type FencedOperation<'a> = &'a mut dyn FnMut(
        &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(), SearchError>>;

    /// The short budget belongs to the OPEN, not to the store the open returns. That store is
    /// the daemon's for the rest of its life and shares its database with the embedding pass,
    /// which holds the WAL writer far longer than an admission may wait — a live write left on
    /// the admission budget would start failing where it used to wait and succeed.
    ///
    /// The refusal on the short budget, measured in the same held window, is the control: it
    /// proves the peer's lock really does block writes and that 100 ms really is too little, so
    /// the engine's success below is a property of its budget and not of an idle database.
    #[test]
    fn a_fenced_open_leaves_the_engine_on_the_operational_budget() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("live.db");
        let root = dir.path().join("cf");
        fs::create_dir_all(root.join("CommonModules/А/Ext")).unwrap();
        fs::write(
            root.join("CommonModules/А/Ext/Module.bsl"),
            "Процедура А() Экспорт\nКонецПроцедуры\n",
        )
        .unwrap();
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();

        let holder_path = db_path.clone();
        let (locked, wait_for_lock) = std::sync::mpsc::channel();
        let (control_done, wait_for_control) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&holder_path).unwrap();
            conn.busy_timeout(std::time::Duration::from_millis(0)).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            // Held until the control has run — otherwise a release that slipped in first would
            // let the control succeed and the test would pass on an idle database.
            wait_for_control
                .recv_timeout(HANG_WATCHDOG)
                .expect("test releases the held database lock");
            std::thread::sleep(std::time::Duration::from_millis(300));
            conn.execute_batch("COMMIT").unwrap();
        });
        wait_for_lock.recv_timeout(HANG_WATCHDOG).expect("the lock holder has started");

        let impatient = rusqlite::Connection::open(&db_path).unwrap();
        impatient.busy_timeout(crate::store::FENCED_OPEN_BUSY_TIMEOUT).unwrap();
        assert!(
            impatient.execute_batch("BEGIN IMMEDIATE").is_err(),
            "control: the peer's write lock must actually refuse the admission budget"
        );
        control_done.send(()).unwrap();

        let indexed = engine.index_directory_fts(&root);
        holder.join().unwrap();
        assert!(
            indexed.is_ok(),
            "a live write waits the peer out on the operational budget: {indexed:?}"
        );
    }

    /// The budget an admission may spend waiting on SQLite is the point of the split. Under the
    /// fence a wait is an interprocess lock and the lease's lifecycle mutex held for its whole
    /// length, so a peer's write transaction must be waited out ACROSS admissions, never inside
    /// one. Whether it was is a COUNT, not a duration: the peer holds until the open comes back
    /// for a second admission, so an open that waited inside the first one never arrives and the
    /// count stays at one. Nothing here compares wall-clock readings, which on a loaded machine
    /// measure the scheduler as much as the code.
    ///
    /// The peer is pre-created and already migrated so the contention is the writer reservation
    /// `migrate_structural_schema` takes on every open — a `journal_mode` switch is refused
    /// outright instead of waited out, which would measure the retry rather than the wait.
    #[test]
    fn a_contended_fenced_open_never_spans_the_contention_in_one_admission() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("contended.db");
        drop(crate::store::Store::open(&db_path).unwrap());

        let admissions = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = std::sync::Arc::clone(&admissions);
        let holder_path = db_path.clone();
        let (locked, wait_for_lock) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&holder_path).unwrap();
            conn.busy_timeout(std::time::Duration::from_millis(0)).unwrap();
            conn.execute_batch("BEGIN IMMEDIATE").unwrap();
            locked.send(()).unwrap();
            // Held until the open has been admitted twice, so the release is caused by the
            // behaviour under test rather than by a clock. The deadline only keeps a failing
            // build from hanging: an open that never comes back releases on it and fails below.
            let give_up = std::time::Instant::now() + HANG_WATCHDOG;
            while observed.load(std::sync::atomic::Ordering::SeqCst) < 2
                && std::time::Instant::now() < give_up
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            conn.execute_batch("COMMIT").unwrap();
        });
        wait_for_lock.recv_timeout(HANG_WATCHDOG).expect("the lock holder has started");

        let opened = {
            let mut apply = |operation: FencedOperation<'_>| {
                admissions.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut checkpoint = || ControlFlow::Continue(());
                match operation(&mut checkpoint) {
                    ControlFlow::Continue(value) => FenceOutcome::Applied(value),
                    ControlFlow::Break(()) => FenceOutcome::Released,
                }
            };
            SearchEngine::open_store_fenced(&db_path, "test", &mut apply).unwrap()
        };
        holder.join().unwrap();

        assert!(
            matches!(opened, FenceOutcome::Applied(_)),
            "the open still succeeds once the peer commits"
        );
        assert!(
            admissions.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "the peer was waited out inside a single admission: it took {} of them",
            admissions.load(std::sync::atomic::Ordering::SeqCst)
        );
    }

    /// Losing the bootstrap race must cost admissions, not one long-held admission. The fence
    /// carries both the interprocess lock and the lease's lifecycle mutex, so a retry loop that
    /// slept inside a single admission would stall shutdown and every peer claim for the whole
    /// backoff. Counting admissions is what tells the two apart: waiting inside the fence shows
    /// up as one, waiting outside it as one per attempt.
    ///
    /// The second half is the control. Without it the assertion would also hold for a fence that
    /// refused to admit anything at all, and for an open that never retried.
    #[test]
    fn each_bootstrap_retry_is_its_own_admission() {
        fn count_admissions(db_path: &Path, forced_retries: u32) -> (usize, bool) {
            crate::store::FORCE_BOOTSTRAP_RETRIES.with(|left| left.set(forced_retries));
            let mut admissions = 0usize;
            let opened = {
                let mut apply = |operation: FencedOperation<'_>| {
                    admissions += 1;
                    let mut checkpoint = || ControlFlow::Continue(());
                    match operation(&mut checkpoint) {
                        ControlFlow::Continue(result) => FenceOutcome::Applied(result),
                        ControlFlow::Break(()) => FenceOutcome::Released,
                    }
                };
                SearchEngine::open_store_fenced(db_path, "test", &mut apply).unwrap()
            };
            crate::store::FORCE_BOOTSTRAP_RETRIES.with(|left| left.set(0));
            (admissions, matches!(opened, FenceOutcome::Applied(_)))
        }

        let dir = stdx::test_temp::tempdir().unwrap();

        let (admissions, opened) = count_admissions(&dir.path().join("raced.db"), 2);
        assert!(opened, "the open still succeeds once the race is over");
        assert_eq!(
            admissions, 3,
            "two lost races and the winning open are three admissions, not one held across both \
             backoffs"
        );

        let (admissions, opened) = count_admissions(&dir.path().join("clean.db"), 0);
        assert!(opened, "an unraced open succeeds");
        assert_eq!(admissions, 1, "an unraced open costs exactly one admission");
    }

    /// Staging releases the engine lock so its scan does not hold the lease, so the commit runs
    /// against a cache other threads have been free to change. The transition must MERGE into
    /// what it finds, never install a picture taken before the window — and the class of things
    /// the window can admit is open, so the test names two members that fail differently: a
    /// point mark, which lives in the dirty map, and a settled overlay entry, which lives in
    /// `entries` and answers searches. A commit that replaced the cache wholesale would lose
    /// each of them, and a guard that only compared dirty marks would still lose the second.
    ///
    /// The transition itself applying is the control: an assertion about what SURVIVES a
    /// commit is satisfied trivially by a commit that never happens.
    #[test]
    fn work_admitted_in_the_commit_window_survives_the_root_transition() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        let extension_file = extension.join("CommonModules/Один/Ext/Module.bsl");
        fs::create_dir_all(extension_file.parent().unwrap()).unwrap();
        fs::write(&extension_file, "Процедура Расширение() Экспорт\nКонецПроцедуры\n").unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        // The overlay is inert until initialized, and a settled entry is the point of the second
        // half of this test.
        engine.initialize_workspace_overlay_clean().unwrap();

        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let validated = engine
            .workspace_roots_transition_seed(next)
            .unwrap()
            .plan()
            .unwrap()
            .revalidate()
            .unwrap()
            .unwrap();
        let mut staged =
            engine.stage_validated_workspace_roots_transition(validated).unwrap().unwrap();

        // The window. Both edits are to the CONFIGURATION root, which this transition does not
        // touch: it only adds an extension root.
        let settled = configuration.join("Улаженный.bsl");
        fs::write(&settled, "Процедура Улажена()\nКонецПроцедуры\n").unwrap();
        assert!(engine.mark_workspace_path_dirty(&settled).unwrap());
        crate::point_refresh::point_refresh_for_test(&engine).expect("a dirty key to refresh");
        assert_eq!(
            engine.text_search("Улажена", 10, Some("code")).unwrap().len(),
            1,
            "the settled entry answers before the commit"
        );

        // Marked AFTER the settle: a refresh reads every dirty path it finds, not only the ones
        // it was handed snapshots for, so a mark made earlier would be settled by the call above
        // and the first half of this test would prove nothing.
        let marked = configuration.join("Помеченный.bsl");
        fs::write(&marked, "Процедура Помечена()\nКонецПроцедуры\n").unwrap();
        assert!(engine.mark_workspace_path_dirty(&marked).unwrap());
        let marked_key = FileKey::configuration("Помеченный.bsl");

        let mut permit = || ControlFlow::Continue(());
        let outcome = engine.apply_staged_workspace_roots_transition(&mut staged, &mut permit);
        assert!(
            matches!(
                outcome,
                ControlFlow::Continue(Ok(super::WorkspaceRootsTransitionOutcome::Applied { .. }))
            ),
            "the transition still commits: {outcome:?}"
        );
        assert_eq!(
            engine.workspace_roots().map(|roots| roots.ids().count()),
            Some(2),
            "the control: the extension root really was installed"
        );
        // The transition is one of the index-write paths: the spellings it published are
        // recorded beside their keys, so a removal arriving as that path finds it
        // (github#192).
        let extension_key = engine
            .workspace_file_key(&extension_file)
            .expect("the transition published the extension's module");
        let declared_spelling = engine
            .workspace_roots()
            .expect("the transition installed its roots")
            .resolve(&extension_key)
            .expect("the key names a file");
        assert_eq!(
            engine.store().path_spelling_key(&declared_spelling.to_string_lossy(), "code").unwrap(),
            Some(extension_key),
            "the transition records the spellings of the files it published",
        );

        assert!(
            engine.workspace_overlay_dirty_paths().unwrap().contains(&marked_key),
            "a mark admitted after staging survives the commit"
        );
        assert_eq!(
            engine.text_search("Улажена", 10, Some("code")).unwrap().len(),
            1,
            "an overlay entry settled after staging survives the commit"
        );
    }

    #[test]
    fn cancelled_root_transition_publishes_nothing_and_retries_the_same_staging() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        let extension_file = extension.join("CommonModules/Один/Ext/Module.bsl");
        fs::create_dir_all(extension_file.parent().unwrap()).unwrap();
        let content = (0..=WORKSPACE_APPLY_BATCH_ROWS)
            .map(|index| format!("Процедура Расширение{index}() Экспорт\nКонецПроцедуры\n"))
            .collect::<String>();
        fs::write(extension_file, content).unwrap();

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let roots_before = engine.workspace_roots().cloned();
        let files_before = engine.file_count().unwrap();
        let vectors_before = engine.vector_count();
        let cache_before = engine.workspace_overlay_stats().unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let validated = engine
            .workspace_roots_transition_seed(next)
            .unwrap()
            .plan()
            .unwrap()
            .revalidate()
            .unwrap()
            .unwrap();
        let mut staged =
            engine.stage_validated_workspace_roots_transition(validated).unwrap().unwrap();

        let mut checkpoints = 0;
        let outcome = engine.apply_staged_workspace_roots_transition(&mut staged, &mut || {
            checkpoints += 1;
            if checkpoints == 2 {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        assert!(outcome.is_break());
        assert_eq!(checkpoints, 2, "the transaction checks again after one 64-row slice");
        assert_eq!(engine.workspace_roots(), roots_before.as_ref());
        assert_eq!(engine.file_count().unwrap(), files_before);
        assert_eq!(engine.vector_count(), vectors_before);
        assert_eq!(engine.workspace_overlay_stats().unwrap(), cache_before);
        assert!(engine.text_search("Расширение64", 10, Some("code")).unwrap().is_empty());

        let mut permit = || ControlFlow::Continue(());
        assert!(matches!(
            engine.apply_staged_workspace_roots_transition(&mut staged, &mut permit),
            ControlFlow::Continue(Ok(super::WorkspaceRootsTransitionOutcome::Applied { .. }))
        ));
        assert_eq!(engine.file_count().unwrap(), files_before + 1);
        assert_eq!(engine.text_search("Расширение64", 10, Some("code")).unwrap().len(), 1);
    }

    #[test]
    fn compatibility_root_replacement_keeps_serving_when_the_scan_is_incomplete() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        write_transition_module(&configuration, "Конфигурация");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        engine.index_directory_fts(&configuration).unwrap();
        let missing = workspace.join("missing-extension");
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&missing),
        )
        .0;

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            engine.set_workspace_roots(next);
        }));

        assert!(result.is_ok(), "the compatibility path must not panic on a live failure");
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert_eq!(engine.text_search("Конфигурация", 10, Some("code")).unwrap().len(), 1);
    }

    #[test]
    fn a_baseline_mode_change_supersedes_a_prepared_root_plan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine.set_serves_external_baseline(false).unwrap();

        assert_eq!(
            engine
                .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
                .unwrap(),
            super::WorkspaceRootsTransitionOutcome::Superseded
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert!(engine.text_search("Расширение", 10, Some("code")).unwrap().is_empty());
    }

    #[test]
    fn a_manifest_change_supersedes_a_prepared_root_plan() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");
        let relative = "CommonModules/Один/Ext/Module.bsl";

        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        engine.set_serves_external_baseline(true).unwrap();
        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-before".to_owned(),
                snapshot_fingerprint: Some("before".to_owned()),
                files: Vec::new(),
            })
            .unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();

        engine
            .store()
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "snap-after".to_owned(),
                snapshot_fingerprint: Some("after".to_owned()),
                files: vec![crate::BaselineManifestFile {
                    root_id: "cfe/one".to_owned(),
                    collection: "code".to_owned(),
                    path: relative.to_owned(),
                    file_fingerprint: "remote-version".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-extension".to_owned(),
                }],
            })
            .unwrap();

        assert_eq!(
            engine
                .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
                .unwrap(),
            super::WorkspaceRootsTransitionOutcome::Superseded
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
        assert_eq!(engine.workspace_overlay_stats().unwrap().unwrap().overlay_files, 0);
    }

    #[test]
    fn a_semantic_source_change_supersedes_a_prepared_root_plan() {
        struct Provider;
        impl crate::ports::GraphContextProvider for Provider {
            fn graph_context(
                &self,
                _rel_path: &str,
                _symbol_name: &str,
                _kind: &str,
            ) -> Option<String> {
                Some("new graph".to_owned())
            }
        }

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        let configuration = workspace.join("cf");
        let extension = workspace.join("cfe/one");
        write_transition_module(&configuration, "Конфигурация");
        write_transition_module(&extension, "Расширение");
        let mut engine = SearchEngine::fts_only(&dir.path().join("search.db")).unwrap();
        let initial = crate::WorkspaceRoots::build(&workspace, &configuration, &[]).0;
        engine.initialize_workspace_roots(initial.clone()).unwrap();
        let next = crate::WorkspaceRoots::build(
            &workspace,
            &configuration,
            std::slice::from_ref(&extension),
        )
        .0;
        let plan = engine.workspace_roots_transition_seed(next).unwrap().plan().unwrap();
        engine.set_graph_context_provider(Arc::new(Provider));

        assert_eq!(
            engine
                .apply_validated_workspace_roots_transition(plan.revalidate().unwrap().unwrap())
                .unwrap(),
            super::WorkspaceRootsTransitionOutcome::Superseded
        );
        assert_eq!(engine.workspace_roots(), Some(&initial));
    }

    #[test]
    fn reference_collection_replace_is_atomic_stamped_and_idempotent() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("reference-search.db");
        let old = [Document {
            title: "Old".to_owned(),
            body: "olduniquemarker".to_owned(),
            kind: "type".to_owned(),
        }];
        let new = [
            Document {
                title: "New".to_owned(),
                body: "newuniquemarker".to_owned(),
                kind: "type".to_owned(),
            },
            Document {
                title: "Property".to_owned(),
                body: "property marker".to_owned(),
                kind: "property".to_owned(),
            },
        ];
        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        assert!(
            engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp-old",
                    &old,
                    None
                )
                .unwrap()
                .written
        );
        assert!(
            engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp-new",
                    &new,
                    None
                )
                .unwrap()
                .written
        );
        assert!(
            !engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp-new",
                    &new,
                    None
                )
                .unwrap()
                .written
        );
        assert!(engine.text_search("olduniquemarker", 10, Some("platform")).unwrap().is_empty());
        assert_eq!(engine.text_search("newuniquemarker", 10, Some("platform")).unwrap().len(), 1);
        assert_eq!(engine.load_indexed_documents(Some("platform")).unwrap().len(), 2);
        let integrity: String = rusqlite::Connection::open(&db_path)
            .unwrap()
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
    }

    /// Метка корпуса называет эмбеддер, которым он записан.
    ///
    /// Иначе корпус, записанный демоном без эмбеддера, совпадает по метке с тем,
    /// что нужен демону с эмбеддером: ранний выход считает его свежим, векторов у
    /// коллекции не появляется никогда, а семантический поиск по справке молча пуст.
    #[test]
    fn a_corpus_written_without_an_embedder_is_stamped_as_such() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("reference-search.db");
        let documents = [Document {
            title: "Массив".to_owned(),
            body: "uniquemarker".to_owned(),
            kind: "type".to_owned(),
        }];

        let mut engine = SearchEngine::fts_only(&db_path).unwrap();
        assert!(
            engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp",
                    &documents,
                    None
                )
                .unwrap()
                .written
        );
        assert!(
            !engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp",
                    &documents,
                    None
                )
                .unwrap()
                .written,
            "тот же движок и тот же корпус второй раз не переписываются"
        );

        assert_eq!(
            engine.store.reference_collection_fingerprint("platform").unwrap().as_deref(),
            Some(SearchEngine::reference_stamp("fp", None, None).as_str()),
            "записанная метка обязана называть отсутствие эмбеддера"
        );
        assert_ne!(
            SearchEngine::reference_stamp("fp", None, None),
            SearchEngine::reference_stamp("fp", Some("bge-m3"), Some(1024)),
            "корпус без векторов не годится движку, который умеет векторы"
        );
        assert_ne!(
            SearchEngine::reference_stamp("fp", Some("bge-m3"), Some(1024)),
            SearchEngine::reference_stamp("fp", Some("e5-large"), Some(1024)),
            "векторы чужой модели не годятся"
        );
        assert_ne!(
            SearchEngine::reference_stamp("fp", Some("bge-m3"), Some(1024)),
            SearchEngine::reference_stamp("fp", Some("bge-m3"), Some(512)),
            "векторы другой размерности не годятся"
        );
    }

    /// Недоступный эмбеддер отнимает у справки семантику, но не лексику.
    ///
    /// Отмечен `ignore`: живого места для внедрения отказа нет, а настоящий недоступный
    /// эмбеддер отрабатывает десять попыток с нарастающей паузой — около трёх минут.
    /// Запускать точечно: `cargo test -p bsl-search --lib -- --ignored lexical`.
    #[test]
    #[ignore = "недоступный эмбеддер ретраится ~160 с; запускать точечно"]
    fn an_unreachable_embedder_still_publishes_the_corpus_lexically() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("reference-search.db");
        let documents = [Document {
            title: "Массив".to_owned(),
            body: "uniquemarker".to_owned(),
            kind: "type".to_owned(),
        }];

        let config = crate::SearchConfig {
            embedder: crate::EmbedderConfig {
                // Порт 1 закрыт: соединение отвергается сразу, отказ настоящий.
                base_url: "http://127.0.0.1:1".to_owned(),
                model: "unreachable-model".to_owned(),
                dim: Some(8),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut engine = SearchEngine::new(&db_path, config).unwrap();

        let outcome = engine
            .replace_reference_collection_if_stale(
                "platform",
                "platform://docs",
                "fp",
                &documents,
                None,
            )
            .expect("отказ эмбеддера не отменяет публикацию корпуса");

        assert!(outcome.written);
        assert_eq!(engine.text_search("uniquemarker", 10, Some("platform")).unwrap().len(), 1);
        assert_eq!(
            engine.store.reference_collection_fingerprint("platform").unwrap().as_deref(),
            Some(SearchEngine::reference_stamp("fp", None, None).as_str()),
            "корпус без векторов обязан быть помечен как таковой — иначе рабочий эмбеддер \
             никогда его не переберёт"
        );
    }

    /// Запись в коллекцию мимо штампующего пути метку снимает.
    ///
    /// В коллекцию `platform` пишет не только публикация локального корпуса: ветка
    /// внешнего справочного базиса синхронизирует туда чужой снимок и удаляет
    /// локальный документ. Уцелевшая метка после такой записи говорит о корпусе,
    /// которого в коллекции уже нет, и следующая публикация молча не состоится.
    #[test]
    fn a_write_past_the_stamping_path_drops_the_stamp() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let documents = [Document {
            title: "Массив".to_owned(),
            body: "uniquemarker".to_owned(),
            kind: "type".to_owned(),
        }];

        for foreign in ["sync", "remove"] {
            let db_path = dir.path().join(format!("reference-{foreign}.db"));
            let mut engine = SearchEngine::fts_only(&db_path).unwrap();
            assert!(
                engine
                    .replace_reference_collection_if_stale(
                        "platform",
                        "platform://docs",
                        "fp",
                        &documents,
                        None
                    )
                    .unwrap()
                    .written
            );

            match foreign {
                "sync" => {
                    engine.sync_indexed_documents_in_collection("platform", &[], None).unwrap();
                }
                _ => engine.remove_file("platform://docs", "platform").unwrap(),
            }

            assert_eq!(
                engine.store.reference_collection_fingerprint("platform").unwrap(),
                None,
                "после записи мимо штампующего пути ({foreign}) метка обязана исчезнуть"
            );
            assert!(
                engine
                    .replace_reference_collection_if_stale(
                        "platform",
                        "platform://docs",
                        "fp",
                        &documents,
                        None
                    )
                    .unwrap()
                    .written,
                "тот же корпус обязан быть записан заново ({foreign})"
            );
            assert_eq!(engine.text_search("uniquemarker", 10, Some("platform")).unwrap().len(), 1);
        }
    }

    #[test]
    fn concurrent_reference_writers_commit_one_generation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("reference-search.db");
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (start_a_tx, start_a_rx) = std::sync::mpsc::channel();
        let (start_b_tx, start_b_rx) = std::sync::mpsc::channel();
        let (result_a_tx, result_a_rx) = std::sync::mpsc::channel();
        let (result_b_tx, result_b_rx) = std::sync::mpsc::channel();
        let engines =
            [SearchEngine::fts_only(&db_path).unwrap(), SearchEngine::fts_only(&db_path).unwrap()];
        let mut engines = engines.into_iter();
        let mut handles = Vec::new();
        for (mut engine, start_rx, result_tx) in [
            (engines.next().unwrap(), start_a_rx, result_a_tx),
            (engines.next().unwrap(), start_b_rx, result_b_tx),
        ] {
            let ready_tx = ready_tx.clone();
            handles.push(std::thread::spawn(move || {
                let documents = [Document {
                    title: "Shared".to_owned(),
                    body: "shared generation marker".to_owned(),
                    kind: "type".to_owned(),
                }];
                ready_tx.send(()).expect("test receives reference writer readiness");
                start_rx
                    .recv_timeout(HANG_WATCHDOG)
                    .expect("test releases concurrent reference writer");
                let outcome = engine
                    .replace_reference_collection_if_stale(
                        "platform",
                        "platform://docs",
                        "fp-shared",
                        &documents,
                        None,
                    )
                    .unwrap();
                let hits =
                    engine.text_search("shared generation marker", 10, Some("platform")).unwrap();
                result_tx
                    .send((outcome, hits.len(), engine.loaded_reference_fingerprint.clone()))
                    .expect("test receives reference writer result");
            }));
        }
        drop(ready_tx);
        ready_rx.recv_timeout(HANG_WATCHDOG).expect("first reference writer is ready");
        ready_rx.recv_timeout(HANG_WATCHDOG).expect("second reference writer is ready");
        start_a_tx.send(()).expect("first writer waits for release");
        start_b_tx.send(()).expect("second writer waits for release");
        let outcomes = [
            result_a_rx.recv_timeout(HANG_WATCHDOG).expect("first reference writer completes"),
            result_b_rx.recv_timeout(HANG_WATCHDOG).expect("second reference writer completes"),
        ];
        for handle in handles {
            handle.join().expect("reference writer exits");
        }
        let stamp = SearchEngine::reference_stamp("fp-shared", None, None);
        assert_eq!(outcomes.iter().filter(|(outcome, _, _)| outcome.written).count(), 1);
        assert!(outcomes.iter().all(|(outcome, hits, loaded)| {
            outcome.committed_fingerprint == stamp
                && *hits == 1
                && loaded.as_deref() == Some(stamp.as_str())
        }));
    }

    #[test]
    fn reference_collection_publish_is_process_safe_for_absent_and_stale_db() {
        const CHILD: &str = "BSL_SEARCH_REFERENCE_WRITER_CHILD";
        if let Ok(worker) = std::env::var(CHILD) {
            let root = std::path::PathBuf::from(
                std::env::var("BSL_SEARCH_REFERENCE_WRITER_ROOT").unwrap(),
            );
            let ready = root.join(format!("ready-{worker}"));
            fs::write(&ready, b"ready").unwrap();
            let start = root.join("start");
            let deadline = std::time::Instant::now() + HANG_WATCHDOG;
            while !start.exists() {
                assert!(std::time::Instant::now() < deadline, "parent never released start gate");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let documents = [Document {
                title: "ProcessSafe".to_owned(),
                body: "processsafemarker".to_owned(),
                kind: "type".to_owned(),
            }];
            let mut engine = SearchEngine::fts_only(&root.join("reference-search.db")).unwrap();
            let outcome = engine
                .replace_reference_collection_if_stale(
                    "platform",
                    "platform://docs",
                    "fp-process-safe",
                    &documents,
                    None,
                )
                .unwrap();
            let count = engine.load_indexed_documents(Some("platform")).unwrap().len();
            fs::write(
                root.join(format!("result-{worker}")),
                format!("{}:{count}:{}", outcome.written, outcome.committed_fingerprint),
            )
            .unwrap();
            return;
        }

        for stale in [false, true] {
            let dir = stdx::test_temp::tempdir().unwrap();
            let root = dir.path();
            if stale {
                let mut engine = SearchEngine::fts_only(&root.join("reference-search.db")).unwrap();
                engine
                    .replace_reference_collection_if_stale(
                        "platform",
                        "platform://docs",
                        "fp-stale",
                        &[Document {
                            title: "Stale".to_owned(),
                            body: "stalemarker".to_owned(),
                            kind: "type".to_owned(),
                        }],
                        None,
                    )
                    .unwrap();
            }
            let exe = std::env::current_exe().unwrap();
            let mut children = Vec::new();
            for worker in ["a", "b"] {
                children.push(
                    std::process::Command::new(&exe)
                        .args([
                            "--exact",
                            "engine::tests::reference_collection_publish_is_process_safe_for_absent_and_stale_db",
                        ])
                        .env(CHILD, worker)
                        .env("BSL_SEARCH_REFERENCE_WRITER_ROOT", root)
                        .spawn()
                        .unwrap(),
                );
            }
            let deadline = std::time::Instant::now() + HANG_WATCHDOG;
            while !(root.join("ready-a").exists() && root.join("ready-b").exists()) {
                assert!(std::time::Instant::now() < deadline, "reference writers are not ready");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            fs::write(root.join("start"), b"start").unwrap();
            let child_deadline = std::time::Instant::now() + HANG_WATCHDOG;
            for child in children {
                assert!(wait_test_child(child, child_deadline).unwrap().success());
            }
            let results: Vec<_> = ["a", "b"]
                .map(|worker| fs::read_to_string(root.join(format!("result-{worker}"))).unwrap())
                .into_iter()
                .collect();
            assert_eq!(results.iter().filter(|result| result.starts_with("true:")).count(), 1);
            let expected =
                format!(":1:{}", SearchEngine::reference_stamp("fp-process-safe", None, None));
            assert!(results.iter().all(|result| result.ends_with(&expected)));

            let connection = rusqlite::Connection::open(root.join("reference-search.db")).unwrap();
            assert_eq!(
                connection
                    .query_row::<String, _, _>("PRAGMA integrity_check", [], |row| row.get(0))
                    .unwrap(),
                "ok"
            );
            let chunks: i64 =
                connection.query_row("SELECT COUNT(*) FROM chunks", [], |row| row.get(0)).unwrap();
            let fts: i64 = connection
                .query_row("SELECT COUNT(*) FROM chunks_fts", [], |row| row.get(0))
                .unwrap();
            assert_eq!((chunks, fts), (1, 1));
        }
    }
}

#[cfg(test)]
mod indexing_pass_lifecycle {
    use super::*;

    #[test]
    fn empty_owned_work_waits_for_publication_and_keeps_typed_terminal() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("empty.db");
        let store = Store::open(&path).unwrap();
        let config = SearchConfig::default();
        let progress = IndexProgress::new();
        let mut owner = progress.begin_pass();
        let token = owner.token();
        let result = SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &path,
            &config,
            Some(&token),
            None,
            |op| FenceOutcome::Applied(op()),
            || false,
        )
        .unwrap();
        assert!(matches!(result, FenceOutcome::Applied(_)));
        let snapshot = progress.snapshot().unwrap();
        assert_eq!(snapshot.state, IndexPassState::Running);
        assert_eq!(snapshot.phase, Some(IndexPhase::Persisting));
        assert!(snapshot.counters.is_none());
        owner.finish(IndexPassState::Ready);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Ready);
        let mut owner = progress.begin_pass();
        let token = owner.token();
        let embedder = Embedder::new(config.embedder);
        let result = SearchEngine::run_embedding_pass_owned(
            &store,
            &embedder,
            3,
            1,
            1,
            Some(&token),
            Some(&|| false),
            &mut |op| FenceOutcome::Applied(op()),
            None,
        )
        .unwrap();
        assert!(matches!(result.1, FenceOutcome::Released));
        owner.finish(IndexPassState::Ready);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Cancelled);
    }

    #[test]
    fn best_effort_persistence_keeps_serving_but_never_reports_ready() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let mut store = Store::open(&path).unwrap();
        let chunk = crate::Chunk {
            kind: crate::ChunkKind::Procedure,
            name: "One".into(),
            is_export: false,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "Процедура One()\nКонецПроцедуры".into(),
        };
        store.reindex_file("", "M.bsl", b"hash", &[chunk], Some(&[vec![1.0, 0.0, 0.0]])).unwrap();
        // A directory at the publication destination deterministically refuses the rename.
        std::fs::create_dir(path.with_file_name("search.db.usearch")).unwrap();
        std::fs::write(path.with_file_name("search.db.usearch").join("occupied"), b"fixture")
            .unwrap();
        let progress = IndexProgress::new();
        let mut owner = progress.begin_pass();
        let embedder = Embedder::new(EmbedderConfig { dim: Some(3), ..EmbedderConfig::default() });
        let index = SearchEngine::build_persisted_index_with_progress(
            &store,
            3,
            Some(&embedder),
            Some(&owner.token()),
        )
        .unwrap();
        assert_eq!(index.len(), 1);
        owner.finish(IndexPassState::Ready);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Failed);
        assert!(!progress.is_active());
    }

    #[test]
    fn failed_native_store_read_is_retained_after_guard_cleanup() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let progress = IndexProgress::new();
        let owner = progress.begin_pass();
        let token = owner.token();
        assert!(SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &path,
            &SearchConfig::default(),
            Some(&token),
            None,
            |op| FenceOutcome::Applied(op()),
            || false,
        )
        .is_err());
        drop(owner);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Failed);
    }
}

#[cfg(test)]
mod indexing_local_qualification {
    use super::*;
    use sha2::Digest;
    use std::io::{Read, Write};

    fn config(dim: usize) -> SearchConfig {
        SearchConfig {
            embedder: EmbedderConfig {
                dim: Some(dim),
                base_url: "http://127.0.0.1:0".into(),
                ..EmbedderConfig::default()
            },
            ..SearchConfig::default()
        }
    }
    fn seed(store: &mut Store, vector: Option<Vec<f32>>) {
        let chunk = crate::Chunk {
            kind: crate::ChunkKind::Procedure,
            name: "One".into(),
            is_export: false,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 2,
            text: "Процедура One()\nКонецПроцедуры".into(),
        };
        let vectors = vector.map(|vector| vec![vector]);
        store.reindex_file("", "M.bsl", b"hash", &[chunk], vectors.as_deref()).unwrap();
    }
    fn observe(engine: &SearchEngine) {
        engine.observe_semantic_boot_coverage(
            engine.chunk_count().ok(),
            engine.embedding_count_by_collection("code").ok(),
        );
    }
    #[test]
    fn cold_empty_failed_counts_and_generation_qualified_publication() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let mut engine = SearchEngine::new(&path, config(3)).unwrap();
        observe(&engine);
        assert!(engine.semantic_index_qualification().identity_verified);
        assert!(engine.semantic_index_qualification().coverage_complete);
        engine.observe_semantic_boot_coverage(None, Some(0));
        assert!(!engine.semantic_index_qualification().coverage_complete);
        assert!(!engine.semantic_index_qualification().pending_work);
        seed(&mut engine.store, None);
        observe(&engine);
        assert!(engine.semantic_index_qualification().pending_work);
        let epoch = engine.semantic_index_qualification().epoch;
        engine.invalidate_semantic_coverage();
        engine.observe_semantic_publication(epoch);
        assert!(!engine.semantic_index_qualification().coverage_complete);
        seed(&mut engine.store, Some(vec![1.0, 0.0, 0.0]));
        let owner = IndexProgress::new();
        let mut pass = owner.begin_pass();
        let result = SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &path,
            &config(3),
            Some(&pass.token()),
            None,
            |op| FenceOutcome::Applied(op()),
            || false,
        )
        .unwrap();
        let FenceOutcome::Applied(index) = result else { panic!("publication failed") };
        engine.set_vector_index(index);
        engine.observe_semantic_publication(engine.semantic_index_qualification().epoch);
        pass.finish(IndexPassState::Ready);
        assert!(engine.semantic_index_qualification().coverage_complete);
        assert!(!engine.semantic_index_qualification().pending_work);
    }

    #[test]
    fn blob_fallback_wrong_dimension_and_accepted_sidecar_have_distinct_identity() {
        let dir = stdx::test_temp::tempdir().unwrap();
        for (name, vector_dim) in [("valid", 3), ("wrong", 2)] {
            let path = dir.path().join(format!("{name}.db"));
            let mut store = Store::open(&path).unwrap();
            seed(&mut store, Some(vec![1.0; vector_dim]));
            drop(store);
            let engine = SearchEngine::new(&path, config(3)).unwrap();
            observe(&engine);
            assert!(
                !engine.semantic_index_qualification().identity_verified,
                "BLOB provenance is unknown"
            );
            let epoch = engine.semantic_index_qualification().epoch;
            engine.observe_semantic_publication(epoch);
            assert!(
                !engine.semantic_index_qualification().identity_verified,
                "an unclaimed BLOB cannot be qualified by a publication observation"
            );
            if vector_dim == 2 {
                assert!(!engine.semantic_index_qualification().coverage_complete);
            }
            if vector_dim == 3 {
                drop(engine);
                let warm = SearchEngine::new(&path, config(3)).unwrap();
                observe(&warm);
                assert!(warm.accepted_native_sidecar());
                assert!(warm.semantic_index_qualification().identity_verified);
                assert!(warm.semantic_index_qualification().coverage_complete);
                assert!(warm.search("query", 1, None).is_err());
                assert!(
                    warm.semantic_index_qualification().coverage_complete,
                    "query failure does not invalidate the index"
                );
                warm.store.mark_context_dirty("code", "", "M.bsl").unwrap();
                drop(warm);
                let reopened = SearchEngine::new(&path, config(3)).unwrap();
                observe(&reopened);
                assert!(
                    reopened.semantic_index_qualification().context_pending,
                    "persisted context debt survives restart"
                );
            }
        }
    }

    #[test]
    fn successful_token_profile_publication_qualifies_a_partial_matching_cache() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let tokenizer = br#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0},"unk_token":"[UNK]"}}"#;
        let tokenizer_path = dir.path().join("tokenizer.json");
        std::fs::write(&tokenizer_path, tokenizer).unwrap();
        let tokenizer_hash = sha2::Sha256::digest(tokenizer)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let token_policy = crate::TokenPolicy::load(&tokenizer_path, &tokenizer_hash, 32).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 2048];
            let input_count = loop {
                let read = stream.read(&mut buffer).unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&buffer[..read]);
                let Some(split) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                    continue;
                };
                let headers = String::from_utf8_lossy(&bytes[..split]).to_lowercase();
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .unwrap()
                    .trim()
                    .parse::<usize>()
                    .unwrap();
                if bytes.len() >= split + 4 + length {
                    let request: serde_json::Value =
                        serde_json::from_slice(&bytes[split + 4..]).unwrap();
                    break request["input"].as_array().unwrap().len();
                }
            };
            let data: Vec<_> = (0..input_count)
                .map(|index| serde_json::json!({"index": index, "embedding": [0.0, 1.0, 0.0]}))
                .collect();
            let response = serde_json::json!({"data": data}).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response.len(),
                response
            )
            .unwrap();
        });

        let config = || SearchConfig {
            embedder: EmbedderConfig {
                base_url: format!("http://{address}"),
                model: "fixture".into(),
                dim: Some(3),
                token_policy: Some(token_policy.clone()),
                ..EmbedderConfig::default()
            },
            ..SearchConfig::default()
        };
        let embedder = Embedder::new(config().embedder);
        let path = dir.path().join("partial.db");
        let mut store = Store::open(&path).unwrap();
        let texts = ["Процедура One()\nКонецПроцедуры", "Процедура Two()\nКонецПроцедуры"];
        let chunks = [
            crate::Chunk {
                kind: crate::ChunkKind::Procedure,
                name: "One".into(),
                is_export: false,
                annotations: Vec::new(),
                line_start: 1,
                line_end: 2,
                text: texts[0].into(),
            },
            crate::Chunk {
                kind: crate::ChunkKind::Procedure,
                name: "Two".into(),
                is_export: false,
                annotations: Vec::new(),
                line_start: 3,
                line_end: 4,
                text: texts[1].into(),
            },
        ];
        let first_end = texts[0].len() as u32;
        let second_end = first_end + texts[1].len() as u32;
        let spans = [
            Some(crate::SourceSpan {
                parent_symbol: "One".into(),
                byte_start: 0,
                byte_end: first_end,
                parent_byte_start: 0,
                parent_byte_end: first_end,
                part_index: 1,
                part_count: 1,
            }),
            Some(crate::SourceSpan {
                parent_symbol: "Two".into(),
                byte_start: first_end,
                byte_end: second_end,
                parent_byte_start: first_end,
                parent_byte_end: second_end,
                part_index: 1,
                part_count: 1,
            }),
        ];
        store
            .reindex_file_with_identity_and_source_spans(
                "root",
                "Module.bsl",
                b"partial-cache",
                &chunks,
                Some(&[vec![1.0, 0.0, 0.0]]),
                None,
                embedder.storage_identity(),
                3,
                embedder.token_layout_claim(),
                &spans,
            )
            .unwrap();
        drop(store);

        let mut engine = SearchEngine::new(&path, config()).unwrap();
        assert!(!engine.semantic_index_qualification().identity_verified);
        engine.observe_semantic_boot_coverage(
            engine.chunk_count().ok(),
            engine.embedding_count_by_collection("code").ok(),
        );
        assert!(engine.semantic_index_qualification().pending_work);
        let epoch = engine.semantic_index_qualification().epoch;
        engine.observe_semantic_publication(epoch.wrapping_add(1));
        assert!(!engine.semantic_index_qualification().identity_verified);
        engine.observe_semantic_publication(epoch);
        assert!(
            !engine.semantic_index_qualification().identity_verified,
            "a partial matching cache is not complete evidence"
        );
        let embedder = Embedder::new(config().embedder);
        let mut apply = |operation: &mut dyn FnMut() -> Result<(), SearchError>| {
            FenceOutcome::Applied(operation())
        };
        let mut retry = || false;
        let (index, outcome) = SearchEngine::run_embedding_pass_owned(
            &engine.store,
            &embedder,
            3,
            32,
            1,
            None,
            None,
            &mut apply,
            Some(&mut retry),
        )
        .unwrap();
        assert!(matches!(outcome, FenceOutcome::Applied(())));
        server.join().unwrap();
        assert_eq!(index.len(), 2);
        engine.set_vector_index(index);
        engine.observe_semantic_publication(epoch);
        let qualification = engine.semantic_index_qualification();
        assert!(qualification.identity_verified);
        assert!(qualification.coverage_complete);
        assert!(!qualification.pending_work);
    }

    #[test]
    fn malformed_native_vectors_and_mode_changes_cannot_restore_ready() {
        let progress = IndexProgress::new();
        let mut pass = progress.begin_pass();
        SearchEngine::observe_embedding_dimensions(&[vec![1.0, 0.0]], 3, Some(&pass.token()));
        pass.finish(IndexPassState::Ready);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Failed);
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::new(&dir.path().join("search.db"), config(3)).unwrap();
        observe(&engine);
        let epoch = engine.semantic_index_qualification().epoch;
        engine.set_serves_external_baseline(true).unwrap();
        engine.set_serves_external_baseline(false).unwrap();
        engine.observe_semantic_publication(epoch);
        assert!(!engine.semantic_index_qualification().coverage_complete);
    }

    #[test]
    fn committed_drift_context_marks_revoke_readiness_without_clearing_base_proof() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let mut engine = SearchEngine::new(&dir.path().join("search.db"), config(3)).unwrap();
        seed(&mut engine.store, Some(vec![1.0, 0.0, 0.0]));
        engine.index =
            SearchEngine::build_persisted_index(&engine.store, 3, engine.embedder.as_ref())
                .unwrap();
        observe(&engine);
        let key = FileKey::new("", "M.bsl");
        let outcome = engine.apply_prepared_workspace_drift_batch(&[], &[], &[key], &mut || {
            ControlFlow::Continue(())
        });
        assert!(matches!(outcome, ControlFlow::Continue(Ok(_))));
        assert!(engine.semantic_index_qualification().coverage_complete);
        assert!(engine.semantic_index_qualification().context_pending);
    }

    #[test]
    fn native_width_pass_checks_cancel_and_fence_before_probing() {
        use crate::embedder::payload_tests::PayloadServer;

        let server = PayloadServer::new(|_, _| (413, String::new()));
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        {
            let mut store = Store::open(&db).unwrap();
            seed(&mut store, None);
        }
        let mut cfg = SearchConfig { embedder: server.config(4096), ..Default::default() };
        cfg.embedder.dim = None;

        let refused = SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &db,
            &cfg,
            None,
            None,
            |_| FenceOutcome::TransientRefusal,
            || false,
        )
        .unwrap();
        assert!(matches!(refused, FenceOutcome::TransientRefusal));

        let released = SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &db,
            &cfg,
            None,
            Some(&|| false),
            |operation| FenceOutcome::Applied(operation()),
            || false,
        )
        .unwrap();
        assert!(matches!(released, FenceOutcome::Released));
        assert!(
            server.requests().is_empty(),
            "refused or stopped pass must not send a dimension probe"
        );

        let keep_running = std::sync::atomic::AtomicBool::new(true);
        let mut first = true;
        let stopped_during_wait = SearchEngine::embed_pending_chunks_fenced_retrying_owned(
            &db,
            &cfg,
            None,
            Some(&|| keep_running.load(std::sync::atomic::Ordering::SeqCst)),
            |op| {
                if std::mem::take(&mut first) {
                    FenceOutcome::TransientRefusal
                } else {
                    FenceOutcome::Applied(op())
                }
            },
            || {
                keep_running.store(false, std::sync::atomic::Ordering::SeqCst);
                true
            },
        )
        .unwrap();
        assert!(matches!(stopped_during_wait, FenceOutcome::Released));
        assert!(
            server.requests().is_empty(),
            "cancellation during fence retry must prevent the dimension probe"
        );
    }

    #[test]
    fn cancelled_standalone_pass_with_unset_dim_keeps_stored_vectors_and_marks_cancelled() {
        use crate::embedder::payload_tests::PayloadServer;

        let server = PayloadServer::new(|_, _| (413, String::new()));
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        let mut cfg = SearchConfig { embedder: server.config(4096), ..Default::default() };
        cfg.embedder.dim = None;
        {
            let mut store = Store::open(&db).unwrap();
            let chunk = crate::Chunk {
                kind: crate::ChunkKind::Procedure,
                name: "One".into(),
                is_export: false,
                annotations: Vec::new(),
                line_start: 1,
                line_end: 2,
                text: "Процедура One()\nКонецПроцедуры".into(),
            };
            store
                .reindex_file_with_identity_and_source_spans(
                    "",
                    "M.bsl",
                    b"hash",
                    &[chunk],
                    Some(&[vec![1.0, 0.0, 0.0]]),
                    None,
                    "fixture",
                    3,
                    None,
                    &[None],
                )
                .unwrap();
        }
        let progress = IndexProgress::new();
        let idx = SearchEngine::embed_pending_chunks_standalone(
            &db,
            &cfg,
            Some(&progress),
            Some(&|| false),
        )
        .unwrap();
        assert_eq!(idx.len(), 1);
        assert_eq!(progress.snapshot().unwrap().state, IndexPassState::Cancelled);
        assert!(server.requests().is_empty());

        // Cancelling during a failing probe still returns the partial index and Cancelled.
        let progress_during_err = IndexProgress::new();
        let idx_during_err = SearchEngine::embed_pending_chunks_standalone(
            &db,
            &cfg,
            Some(&progress_during_err),
            Some(&|| server.requests().is_empty()),
        )
        .unwrap();
        assert_eq!(idx_during_err.len(), 1);
        assert_eq!(progress_during_err.snapshot().unwrap().state, IndexPassState::Cancelled);

        // Once a probe succeeds with a different width (5 vs stored 3), cancelling afterwards
        // must enforce profile mismatch instead of returning incompatible 3-d vectors.
        let mismatch_server = PayloadServer::new(|_, _| {
            (200, r#"{"data":[{"index":0,"embedding":[1,2,3,4,5]}]}"#.into())
        });
        let mut mismatch_cfg =
            SearchConfig { embedder: mismatch_server.config(4096), ..Default::default() };
        mismatch_cfg.embedder.dim = None;
        let mismatch = SearchEngine::embed_pending_chunks_standalone(
            &db,
            &mismatch_cfg,
            None,
            Some(&|| mismatch_server.requests().is_empty()),
        );
        assert!(
            matches!(mismatch, Err(SearchError::Index(ref msg)) if msg == "embedding profile mismatch"),
            "measured width mismatch must not return incompatible stored vectors"
        );

        // Superseded fence outcome must not be overwritten by Released when should_continue flips.
        let live = std::sync::atomic::AtomicBool::new(true);
        let sup_progress = IndexProgress::new();
        let sup_outcome = SearchEngine::embed_pending_chunks_fenced(
            &db,
            &cfg,
            Some(&sup_progress),
            Some(&|| live.load(std::sync::atomic::Ordering::SeqCst)),
            |_| {
                live.store(false, std::sync::atomic::Ordering::SeqCst);
                FenceOutcome::Superseded
            },
        )
        .unwrap();
        assert!(matches!(sup_outcome, FenceOutcome::Superseded));
        assert_eq!(sup_progress.snapshot().unwrap().state, IndexPassState::Superseded);

        // A cancelled pass must not steal a newer owner's progress generation.
        let shared_progress = IndexProgress::new();
        let newer = std::sync::Mutex::new(None);
        let _ = SearchEngine::embed_pending_chunks_standalone(
            &db,
            &cfg,
            Some(&shared_progress),
            Some(&|| {
                *newer.lock().unwrap() = Some(shared_progress.begin_pass());
                false
            }),
        )
        .unwrap();
        assert!(newer.lock().unwrap().as_ref().unwrap().token().is_running());
        assert!(shared_progress.is_active());
    }

    #[test]
    fn open_fenced_does_not_write_token_layout_claim_when_superseded_during_probe() {
        use crate::embedder::payload_tests::{success, PayloadServer};
        use crate::TokenPolicy;

        let dir = stdx::test_temp::tempdir().unwrap();
        let tokenizer = dir.path().join("tokenizer.json");
        std::fs::write(
            &tokenizer,
            r#"{"version":"1.0","truncation":null,"padding":null,"added_tokens":[],"normalizer":null,"pre_tokenizer":{"type":"Whitespace"},"post_processor":null,"decoder":null,"model":{"type":"WordLevel","vocab":{"[UNK]":0,"document":1,"query":2},"unk_token":"[UNK]"}}"#,
        )
        .unwrap();
        let sha = "0140e7cf55bacdcb49a072e767dd1bc0114c690d6796d3729a0f2cb41cc27bc5";
        let policy = TokenPolicy::load(&tokenizer, sha, 128).unwrap();

        let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_lost = Arc::clone(&lost);
        let server = PayloadServer::new(move |i, body| {
            server_lost.store(true, std::sync::atomic::Ordering::SeqCst);
            success(i, body)
        });
        let mut embedder = server.config(4096);
        embedder.dim = None;
        embedder.token_policy = Some(policy);
        let db = dir.path().join("search.db");

        let outcome = SearchEngine::semantic_overlay_only_fenced(
            &db,
            SearchConfig { embedder, ..Default::default() },
            |op| {
                if lost.load(std::sync::atomic::Ordering::SeqCst) {
                    FenceOutcome::Superseded
                } else {
                    SearchEngine::permit_checkpointed_apply(op)
                }
            },
        )
        .unwrap();
        assert!(matches!(outcome, FenceOutcome::Superseded));

        let conn = rusqlite::Connection::open(&db).unwrap();
        let claim_rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM meta WHERE key = 'token_layout_claim_v1'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(claim_rows, 0, "superseded owner must not write token_layout_claim_v1");
    }

    #[test]
    fn standalone_overlay_plan_reuses_stored_dimension_when_dim_is_unset() {
        let unreachable = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let explicit = EmbedderConfig {
            base_url: format!("http://{unreachable}"),
            model: "test".to_owned(),
            dim: Some(1024),
            api_key: None,
            provider: None,
            ..Default::default()
        };
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        std::fs::write(
            dir.path().join("Module.bsl"),
            "Процедура Первая()\n    Сообщить(1);\nКонецПроцедуры\n",
        )
        .unwrap();
        let store = Store::open(&db_path).unwrap();
        store
            .save_baseline_manifest(&crate::WorkspaceBaselineManifest {
                snapshot_id: "baseline".to_owned(),
                snapshot_fingerprint: None,
                files: Vec::new(),
            })
            .unwrap();
        let roots = WorkspaceRoots::build(dir.path(), dir.path(), &[]).0;
        let embedder = Embedder::new(explicit.clone());
        let keys: Vec<String> = SearchEngine::plan_workspace_overlay_standalone(
            &db_path,
            Some(explicit.clone()),
            &roots,
            true,
            BaselineHashMode::NormalizedChunks,
            HashMap::new(),
            None,
            &HashSet::new(),
        )
        .unwrap()
        .plan()
        .missing_embeddings()
        .keys()
        .cloned()
        .collect();
        assert!(!keys.is_empty());
        let on_disk: HashMap<String, Vec<f32>> =
            keys.into_iter().map(|key| (key, vec![1.0_f32; 1024])).collect();
        store.save_overlay_embedding_cache(embedder.model_id(), 1024, &on_disk).unwrap();
        drop(store);

        let unset = EmbedderConfig { dim: None, native_dim: None, ..explicit };
        let planned = SearchEngine::plan_workspace_overlay_standalone(
            &db_path,
            Some(unset),
            &roots,
            true,
            BaselineHashMode::NormalizedChunks,
            HashMap::new(),
            None,
            &HashSet::new(),
        )
        .unwrap();
        assert!(
            planned.plan().missing_embeddings().is_empty(),
            "HTTP-free overlay plan must reuse compatible on-disk vectors when dim is unset"
        );
    }
}
