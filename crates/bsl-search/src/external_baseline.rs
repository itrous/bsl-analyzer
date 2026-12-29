use crate::domain::{
    BaselineRef, CorpusId, ExternalBaselineBackend, ExternalBaselineConfig, IndexedDocument,
    LexicalHit, SemanticHit, Snapshot, SnapshotId, SnapshotPublishMetadata, SnapshotPublishStats,
};
use crate::error::SearchError;
use crate::ports::{
    BaselineLexicalSearch, BaselineSemanticSearch, EmbeddingStore, SnapshotCatalog,
    SnapshotContentStore, SnapshotPublisher, WorkspaceBaselineManifest,
    WorkspaceBaselineManifestStore,
};
use project_model::SearchBaselineTargetConfig;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// Canonical environment-variable prefix (`BSL_SEARCH_BASELINE` / `BSL_SEARCH_REFERENCE`)
/// used to override snapshot/branch/commit selection for `corpus`.
pub fn baseline_selection_env_prefix(corpus: &CorpusId) -> Option<&'static str> {
    match corpus {
        CorpusId::WorkspaceCode => Some("BSL_SEARCH_BASELINE"),
        CorpusId::Reference => Some("BSL_SEARCH_REFERENCE"),
        CorpusId::Custom(_) => None,
    }
}

/// Builds the effective [`BaselineRef`] for `corpus` by applying environment overrides
/// (`{selection_prefix}_{SNAPSHOT_ID,BRANCH,COMMIT}`) ahead of `target` configuration fields.
pub fn baseline_ref_from_config(
    corpus: CorpusId,
    selection_prefix: &str,
    target: &SearchBaselineTargetConfig,
) -> BaselineRef {
    let env_or_cfg = |suffix: &str, cfg: &Option<String>| {
        std::env::var(format!("{selection_prefix}_{suffix}"))
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| cfg.clone())
    };
    BaselineRef {
        corpus,
        snapshot_id: env_or_cfg("SNAPSHOT_ID", &target.snapshot_id).map(SnapshotId::new),
        branch: env_or_cfg("BRANCH", &target.branch),
        commit: env_or_cfg("COMMIT", &target.commit),
    }
}

mod postgres;
pub use postgres::{ensure_root_ids_portable, ensure_the_roots_mean_the_same_elsewhere};
pub use postgres::{
    parse_postgres_pool_max, postgres_pool_max, PostgresPoolMaxError, POSTGRES_POOL_MAX_ENV,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineSnapshotRecord {
    pub snapshot_id: String,
    pub corpus: String,
    pub fingerprint: Option<String>,
    pub parent_snapshot_id: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub created_at: String,
    pub files: usize,
    pub documents: usize,
}

/// Every snapshot and every branch head of a schema, read in one snapshot of the data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineSnapshotCatalog {
    pub snapshots: Vec<BaselineCatalogSnapshot>,
    pub heads: Vec<BaselineHeadRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineCatalogSnapshot {
    pub snapshot_id: String,
    pub corpus: String,
    pub branch: Option<String>,
    pub parent_snapshot_id: Option<String>,
    /// RFC 3339 in UTC (`…T…Z`), whatever the session's time zone and date style.
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineHeadRecord {
    pub corpus: String,
    pub branch: String,
    pub snapshot_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineCollectionRecord {
    pub collection: String,
    pub files: usize,
    pub documents: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineSnapshotDetails {
    pub snapshot: BaselineSnapshotRecord,
    pub collections: Vec<BaselineCollectionRecord>,
    /// Publication identity read atomically with `snapshot`; absent when unqualified.
    pub semantic_publication: Option<BaselineSemanticPublication>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineSemanticPublication {
    pub model_id: String,
    pub dimension: usize,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineFileObjectRecord {
    pub file_object_id: String,
    pub collection: String,
    pub fingerprint: String,
    pub documents: usize,
    pub snapshots: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineFileObjectReference {
    pub snapshot_id: String,
    /// The source root the referencing file belongs to. Two roots may share one file object
    /// when their files have the same relative path and the same content — that is content
    /// sharing, not a duplicate — so without the root two references are indistinguishable
    /// and the question "where did this row come from" has no answer.
    pub root_id: String,
    pub path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineFileObjectDetails {
    pub file_object: BaselineFileObjectRecord,
    pub references: Vec<BaselineFileObjectReference>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct BaselineEmbeddingStats {
    pub stored: usize,
    pub reused: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineEmbeddingModelRecord {
    pub model_id: String,
    pub dimension: usize,
    pub embeddings: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineEmbeddingCoverageRecord {
    pub model_id: String,
    pub dimension: usize,
    pub active_payloads: usize,
    pub covered_payloads: usize,
    pub embeddings: usize,
}

/// One serving table: its size on disk with indexes and TOAST, and its rows per snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineTableFootprint {
    pub table: String,
    pub total_bytes: u64,
    pub rows_by_snapshot: BTreeMap<String, u64>,
}

impl BaselineTableFootprint {
    pub fn total_rows(&self) -> u64 {
        self.rows_by_snapshot.values().sum()
    }
}

/// The tables that hold nearly all of a schema's space, and those of them this schema lacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineServingFootprint {
    pub tables: Vec<BaselineTableFootprint>,
    /// Tables that are not there at all — `serving_semantic` without the `vector` extension.
    pub missing: Vec<String>,
}

/// What making a snapshot standalone did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlattenOutcome {
    /// The snapshot now holds its whole visible map; `inherited_files` rows were copied in.
    Flattened {
        inherited_files: usize,
    },
    AlreadyStandalone,
    Missing,
}

/// What deleting a snapshot did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    /// A branch head points at it, so it stays.
    IsHead,
    Missing,
}

/// Summary of serving rows cleared for a superseded branch head after publish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SupersededServingCleanupReport {
    pub snapshot_id: String,
    pub lexical_rows_deleted: u64,
    pub semantic_rows_deleted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaselineGcReport {
    pub orphan_file_objects: usize,
    pub orphan_file_object_items: usize,
    pub orphan_semantic_embeddings: usize,
    /// Content no file object of any snapshot uses — the ones `--execute` removes, counting the
    /// content of the file objects it removes in the same run.
    pub orphan_content_objects: usize,
    pub deleted_file_objects: usize,
    pub deleted_file_object_items: usize,
    pub deleted_semantic_embeddings: usize,
    pub deleted_content_objects: usize,
}

/// Whether `admin migrate` builds the semantic ANN index or removes it.
///
/// `Off` is the operational rollback: it still performs the mandatory structural migration,
/// then drops only the index this build manages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SemanticHnswMode {
    #[default]
    On,
    Off,
}

/// What the administrator configured about the embedding identity, if anything.
///
/// These are the explicitly written `search.baseline.embedding` leaves, not the environment:
/// metadata is the source of truth and config only has to agree with it.
#[derive(Debug, Clone, Copy, Default)]
pub struct SemanticHnswOptions<'a> {
    pub mode: SemanticHnswMode,
    pub configured_model: Option<&'a str>,
    pub configured_dimension: Option<usize>,
}

/// What happened to the managed index during one `admin migrate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticHnswOutcome {
    /// The managed index was dropped (`dropped`) or was not there to drop.
    ///
    /// `index` is the name the server actually stores (folded and cut at 63 bytes), so the
    /// operator sees the object this command addressed, not a longer literal that never existed.
    Off {
        dropped: bool,
        index: String,
    },
    /// The database has no `vector` extension, so semantic serving stays unavailable.
    SkippedNoVector,
    /// No embedding identity is known yet; search stays exact until a publish sets one.
    ExactOnlyNoIdentity,
    /// The identity names a dimension above pgvector's HNSW limit; search stays exact.
    ExactOnlyDimension {
        dimension: i32,
    },
    IndexReady {
        index: String,
        dimension: i32,
        build_elapsed: Duration,
    },
}

/// The full answer `admin migrate` prints.
///
/// The GUCs are reported, never changed: a slow build is measured, not repaired by a silent
/// server-wide bump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemanticHnswReport {
    pub outcome: SemanticHnswOutcome,
    pub maintenance_work_mem: Option<String>,
    pub max_parallel_maintenance_workers: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticPublishPhase {
    PrepareRows,
    CopyParentRows,
    WriteServingRows,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SemanticPublishProgress {
    Plan {
        strategy: String,
        changed_files: usize,
        deleted_paths: usize,
        parent_snapshot_id: Option<String>,
        phase_count: usize,
    },
    PhaseStarted {
        phase: SemanticPublishPhase,
        phase_index: usize,
        phase_count: usize,
        detail: String,
    },
    PhaseCompleted {
        phase: SemanticPublishPhase,
        phase_index: usize,
        phase_count: usize,
        elapsed: Duration,
        output_rows: usize,
    },
    Completed {
        total_rows: usize,
        copied_rows: usize,
        inserted_rows: usize,
        missing_embeddings: usize,
        total_elapsed: Duration,
    },
}

#[derive(Debug, Clone)]
pub enum ExternalBaselineAdapter {
    Postgres(postgres::PostgresBaselineAdapter),
}

impl ExternalBaselineAdapter {
    pub fn new(config: ExternalBaselineConfig) -> Result<Self, SearchError> {
        match config.backend {
            ExternalBaselineBackend::Postgres => {
                Ok(Self::Postgres(postgres::PostgresBaselineAdapter::new(config)?))
            }
        }
    }

    pub fn config(&self) -> &ExternalBaselineConfig {
        match self {
            Self::Postgres(adapter) => adapter.config(),
        }
    }

    /// Return an adapter clone configured to require one explicit token-bound file layout.
    pub fn with_token_layout_claim(
        &self,
        layout_version: impl Into<String>,
        claim: impl Into<String>,
    ) -> Result<Self, SearchError> {
        let layout_version = layout_version.into();
        let claim = claim.into();
        match self {
            Self::Postgres(adapter) => {
                Ok(Self::Postgres(adapter.clone().with_token_layout_claim(layout_version, claim)?))
            }
        }
    }

    pub fn ensure_token_layout_claim(
        &self,
        layout_version: &str,
        claim: &str,
    ) -> Result<(), SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.ensure_token_layout_claim(layout_version, claim),
        }
    }

    pub fn list_snapshots(
        &self,
        corpus: Option<&str>,
        branch: Option<&str>,
        commit: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaselineSnapshotRecord>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.list_snapshots(corpus, branch, commit, limit),
        }
    }

    pub fn snapshot_details(
        &self,
        snapshot_id: &str,
    ) -> Result<Option<BaselineSnapshotDetails>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.snapshot_details(snapshot_id),
        }
    }

    pub fn list_file_objects(
        &self,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaselineFileObjectRecord>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.list_file_objects(collection, limit),
        }
    }

    pub fn file_object_details(
        &self,
        file_object_id: &str,
    ) -> Result<Option<BaselineFileObjectDetails>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.file_object_details(file_object_id),
        }
    }

    pub fn store_embeddings(
        &self,
        model_id: &str,
        dimension: usize,
        embeddings: &[(String, Vec<f32>)],
    ) -> Result<BaselineEmbeddingStats, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.store_embeddings(model_id, dimension, embeddings),
        }
    }

    pub fn load_embeddings(
        &self,
        embedding_keys: &[String],
        model_id: &str,
        dimension: usize,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.load_embeddings(embedding_keys, model_id, dimension),
        }
    }

    pub fn ensure_embedding_identity(
        &self,
        model_id: &str,
        dimension: usize,
    ) -> Result<(), SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.ensure_embedding_identity(model_id, dimension),
        }
    }

    pub fn read_embedding_identity(&self) -> Result<Option<(String, usize)>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.read_embedding_identity(),
        }
    }

    pub fn list_embedding_models(
        &self,
        model_id: Option<&str>,
        dimension: Option<usize>,
    ) -> Result<Vec<BaselineEmbeddingModelRecord>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.list_embedding_models(model_id, dimension),
        }
    }

    pub fn embedding_coverage(
        &self,
        model_id: Option<&str>,
        dimension: Option<usize>,
    ) -> Result<Vec<BaselineEmbeddingCoverageRecord>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.embedding_coverage(model_id, dimension),
        }
    }

    pub fn garbage_collect(&self, execute: bool) -> Result<BaselineGcReport, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.garbage_collect(execute),
        }
    }

    pub fn snapshot_catalog(&self) -> Result<BaselineSnapshotCatalog, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.snapshot_catalog(),
        }
    }

    pub fn serving_footprint(&self) -> Result<BaselineServingFootprint, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.serving_footprint(),
        }
    }

    /// Runs raw SQL against the schema, for tests that must set up states no command produces.
    #[cfg(feature = "test-seams")]
    pub fn execute_sql_for_test(&self, sql: &str) -> Result<(), SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.execute_sql_for_test(sql),
        }
    }

    /// Reads raw SQL back with every column as optional text; the query casts its columns.
    #[cfg(feature = "test-seams")]
    pub fn query_text_for_test(&self, sql: &str) -> Result<Vec<Vec<Option<String>>>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.query_text_for_test(sql),
        }
    }

    pub fn flatten_snapshot(&self, snapshot_id: &str) -> Result<FlattenOutcome, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.flatten_snapshot(snapshot_id),
        }
    }

    pub fn delete_snapshot(&self, snapshot_id: &str) -> Result<DeleteOutcome, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.delete_snapshot(snapshot_id),
        }
    }

    pub fn prune_superseded_serving(
        &self,
        corpus: &CorpusId,
        branch: &str,
        active_snapshot_id: &str,
        previous_head_id: &str,
        expected_previous_xmin: Option<&str>,
    ) -> Result<Option<SupersededServingCleanupReport>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.prune_superseded_serving(
                corpus,
                branch,
                active_snapshot_id,
                previous_head_id,
                expected_previous_xmin,
            ),
        }
    }

    pub fn count_non_head_serving_snapshots(
        &self,
        corpus: &CorpusId,
    ) -> Result<usize, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.count_non_head_serving_snapshots(corpus),
        }
    }

    pub fn is_superseded_serving_pruned(&self, snapshot_id: &str) -> Result<bool, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.is_superseded_serving_pruned(snapshot_id),
        }
    }

    pub fn parent_link_enforced(&self) -> Result<bool, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.parent_link_enforced(),
        }
    }

    pub fn migrate_storage(&self) -> Result<(), SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.migrate_storage(),
        }
    }

    pub fn migrate_storage_with(
        &self,
        options: SemanticHnswOptions<'_>,
    ) -> Result<SemanticHnswReport, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.migrate_storage_with(options),
        }
    }

    pub fn check_storage_readiness(&self) -> Result<(), SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.check_storage_readiness(),
        }
    }

    pub fn get_schema_version(&self) -> Result<Option<i32>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.get_schema_version(),
        }
    }

    pub fn lexical_search_baseline(
        &self,
        snapshot_id: &str,
        query: &str,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        match self {
            Self::Postgres(adapter) => {
                adapter.lexical_search_baseline(snapshot_id, query, collection, limit)
            }
        }
    }

    pub fn find_code_definitions_baseline(
        &self,
        snapshot_id: &str,
        symbol_name: &str,
        path_segment: &str,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.find_code_definitions_baseline(
                snapshot_id,
                symbol_name,
                path_segment,
                limit,
            ),
        }
    }

    pub fn populate_serving_semantic(
        &self,
        snapshot_id: &str,
        model_id: &str,
        dimension: usize,
    ) -> Result<usize, SearchError> {
        self.populate_serving_semantic_with_progress(snapshot_id, model_id, dimension, None)
    }

    pub fn populate_serving_semantic_with_progress(
        &self,
        snapshot_id: &str,
        model_id: &str,
        dimension: usize,
        progress: Option<&dyn Fn(SemanticPublishProgress)>,
    ) -> Result<usize, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.populate_serving_semantic_with_progress(
                snapshot_id,
                model_id,
                dimension,
                progress,
            ),
        }
    }

    pub fn semantic_search_baseline(
        &self,
        snapshot_id: &str,
        query_embedding: &[f32],
        model_id: &str,
        dimension: usize,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SemanticHit>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.semantic_search_baseline(
                snapshot_id,
                query_embedding,
                model_id,
                dimension,
                collection,
                limit,
            ),
        }
    }

    pub fn load_baseline_manifest(
        &self,
        snapshot_id: &str,
    ) -> Result<WorkspaceBaselineManifest, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.load_baseline_manifest(snapshot_id),
        }
    }
}

impl EmbeddingStore for ExternalBaselineAdapter {
    fn load_embeddings(
        &self,
        embedding_keys: &[String],
        model_id: &str,
        dimension: usize,
    ) -> Result<HashMap<String, Vec<f32>>, SearchError> {
        ExternalBaselineAdapter::load_embeddings(self, embedding_keys, model_id, dimension)
    }

    fn store_embeddings(
        &self,
        model_id: &str,
        dimension: usize,
        embeddings: &[(String, Vec<f32>)],
    ) -> Result<BaselineEmbeddingStats, SearchError> {
        ExternalBaselineAdapter::store_embeddings(self, model_id, dimension, embeddings)
    }

    fn read_embedding_identity(&self) -> Result<Option<(String, usize)>, SearchError> {
        ExternalBaselineAdapter::read_embedding_identity(self)
    }

    fn ensure_embedding_identity(
        &self,
        model_id: &str,
        dimension: usize,
    ) -> Result<(), SearchError> {
        ExternalBaselineAdapter::ensure_embedding_identity(self, model_id, dimension)
    }

    fn ensure_token_layout_claim(
        &self,
        layout_version: &str,
        claim: &str,
    ) -> Result<(), SearchError> {
        ExternalBaselineAdapter::ensure_token_layout_claim(self, layout_version, claim)
    }
}

impl SnapshotCatalog for ExternalBaselineAdapter {
    fn resolve_baseline(&self, baseline: &BaselineRef) -> Result<Option<Snapshot>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.resolve_baseline(baseline),
        }
    }
}

impl SnapshotContentStore for ExternalBaselineAdapter {
    fn load_snapshot_documents(
        &self,
        snapshot: &Snapshot,
    ) -> Result<Vec<IndexedDocument>, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.load_snapshot_documents(snapshot),
        }
    }
}

impl SnapshotPublisher for ExternalBaselineAdapter {
    fn publish_snapshot(
        &self,
        snapshot: &Snapshot,
        metadata: &SnapshotPublishMetadata,
        documents: &[IndexedDocument],
    ) -> Result<SnapshotPublishStats, SearchError> {
        match self {
            Self::Postgres(adapter) => adapter.publish_snapshot(snapshot, metadata, documents),
        }
    }
}

impl BaselineLexicalSearch for ExternalBaselineAdapter {
    fn lexical_search_baseline(
        &self,
        snapshot_id: &str,
        query: &str,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        ExternalBaselineAdapter::lexical_search_baseline(
            self,
            snapshot_id,
            query,
            collection,
            limit,
        )
    }

    fn find_code_definitions_baseline(
        &self,
        snapshot_id: &str,
        symbol_name: &str,
        path_segment: &str,
        limit: usize,
    ) -> Result<Vec<LexicalHit>, SearchError> {
        ExternalBaselineAdapter::find_code_definitions_baseline(
            self,
            snapshot_id,
            symbol_name,
            path_segment,
            limit,
        )
    }
}

impl BaselineSemanticSearch for ExternalBaselineAdapter {
    fn semantic_search_baseline(
        &self,
        snapshot_id: &str,
        query_embedding: &[f32],
        model_id: &str,
        dimension: usize,
        collection: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SemanticHit>, SearchError> {
        ExternalBaselineAdapter::semantic_search_baseline(
            self,
            snapshot_id,
            query_embedding,
            model_id,
            dimension,
            collection,
            limit,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::ExternalBaselineAdapter;
    use crate::domain::{CorpusId, ExternalBaselineConfig};

    #[test]
    fn external_adapter_constructs_postgres_backend() {
        let adapter = ExternalBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        assert_eq!(adapter.config().schema.as_deref(), Some("bsl_search"));
        assert_eq!(adapter.config().connection, "postgres://example");
        assert!(matches!(adapter, ExternalBaselineAdapter::Postgres(_)));
    }

    #[test]
    fn invalid_schema_is_rejected_before_runtime_use() {
        let error = ExternalBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bad-schema"),
        )
        .unwrap_err();

        assert!(error.to_string().contains("invalid postgres schema"));
        let _ = CorpusId::WorkspaceCode;
    }
}
