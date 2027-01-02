mod admin;
mod definitions;
mod migration;
mod publish;
mod schema_ddl;
mod semantic_publish;
mod serving;
mod serving_cleanup;
mod visibility;

#[cfg(test)]
use migration::{resolve_admin_identity, AdminIdentity, MetadataIdentity};
#[cfg(test)]
use publish::{
    file_object_id_for, fingerprint_file_documents, group_documents_by_file,
    unique_content_object_rows, ContentObjectRow,
};
use publish::{
    insert_snapshot_file_rows, log_semantic_publish_phase_timings, source_span_from_row,
    EffectiveSnapshotSummary, FileObjectItem, PendingSemanticRow, PreparedSemanticRows,
    SemanticPublishLogStats, SemanticPublishPhaseTimings, SemanticPublishPlan,
    SemanticPublishStrategy, ServingSemanticRow, SnapshotFileRow, VisibleFileKey,
    VisibleSnapshotFile,
};
use semantic_publish::{
    has_sql_state, invalidate_semantic_publication_for_snapshot, load_embeddings_from_client,
    load_snapshot_catalog, read_embedding_identity_in, semantic_publication_setting,
};
#[cfg(test)]
use semantic_publish::{
    semantic_publication_complete, semantic_publish_phase_count, semantic_publish_plan,
    semantic_publish_strategy,
};
#[cfg(test)]
use serving::{hnsw_supported_dimension, SEMANTIC_SEARCH_SQL};
use serving::{serving_row_key, source_spans_for_serving_rows};
use visibility::{
    collect_active_embedding_keys, effective_snapshot_summary, effective_snapshot_totals_batch,
    file_object_record_from_row, load_snapshot_deletion_keys, load_snapshot_file_rows,
    materialize_visible_snapshot_file_map, materialize_visible_snapshot_files,
    pool_connection_reason_code, query_string_column, snapshot_ancestry_ids,
    snapshot_record_from_metadata_row, sql_column_list, sql_text_array, truncate_identifier,
    validate_identifier,
};
pub use visibility::{ensure_root_ids_portable, ensure_the_roots_mean_the_same_elsewhere};
#[cfg(test)]
use visibility::{
    fold_visible_files, observe_planning_isolation, MAP_READ_STATEMENTS,
    OBSERVED_PLANNING_ISOLATION,
};

use crate::domain::{
    BaselineRef, CorpusId, ExternalBaselineConfig, IndexedDocument, LexicalHit, SemanticHit,
    Snapshot, SnapshotPublishMetadata, SnapshotPublishStats, SourceSpan,
};
use crate::error::{reason, ReasonCode, SearchError};
use crate::external_baseline::{
    BaselineCatalogSnapshot, BaselineCollectionRecord, BaselineEmbeddingCoverageRecord,
    BaselineEmbeddingModelRecord, BaselineEmbeddingStats, BaselineFileObjectDetails,
    BaselineFileObjectRecord, BaselineFileObjectReference, BaselineGcReport, BaselineHeadRecord,
    BaselineSemanticPublication, BaselineServingFootprint, BaselineSnapshotCatalog,
    BaselineSnapshotDetails, BaselineSnapshotRecord, BaselineTableFootprint, DeleteOutcome,
    FlattenOutcome, SemanticHnswMode, SemanticHnswOptions, SemanticHnswOutcome, SemanticHnswReport,
    SemanticPublishPhase, SemanticPublishProgress, SupersededServingCleanupReport,
};
use crate::ports::{
    BaselineLexicalSearch, BaselineSemanticSearch, SnapshotCatalog, SnapshotContentStore,
    SnapshotPublisher, WorkspaceBaselineManifestStore,
};
use postgres::{GenericClient, NoTls, Row, Transaction};
use r2d2_postgres::{r2d2::Pool, PostgresConnectionManager};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SCHEMA_METADATA_TABLE: &str = "_schema_metadata_";
const EMBEDDING_MODEL_SETTING: &str = "embedding_model";
const EMBEDDING_DIMENSION_SETTING: &str = "embedding_dimension";
const TOKEN_LAYOUT_VERSION_SETTING: &str = "token_layout_version";
const TOKEN_LAYOUT_CLAIM_SETTING: &str = "token_layout_claim";
const TOKEN_LAYOUT_PARTS_TABLE: &str = "file_object_parts";
/// Whether a carrier has to be there at all.
///
/// `serving_semantic` exists only where the `vector` extension does, and a database without it is
/// fully usable for everything else. That is the ONLY difference the two kinds make: an absent
/// optional carrier is not a fault, while an absent mandatory one is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CarrierObligation {
    Required,
    Optional,
}

/// The carriers of file identity and the key each one must have.
///
/// One list, consulted by the migration that builds the keys and by the readiness check that
/// answers for them. Two lists would be two answers to the same question, and the one nobody
/// looked at would be the wrong one — so obligation is a FIELD here, not a second list.
const ROOTED_CARRIER_KEYS: [(&str, &[&str], CarrierObligation); 4] = [
    (
        "snapshot_files",
        &["snapshot_id", "collection", "root_id", "path"],
        CarrierObligation::Required,
    ),
    (
        "snapshot_deletions",
        &["snapshot_id", "collection", "root_id", "path"],
        CarrierObligation::Required,
    ),
    (
        "serving_lexical",
        &["snapshot_id", "collection", "root_id", "path", "ordinal"],
        CarrierObligation::Required,
    ),
    (
        "serving_semantic",
        &["snapshot_id", "model_id", "collection", "root_id", "path", "ordinal"],
        CarrierObligation::Optional,
    ),
];

const REQUIRED_STORAGE_TABLES: &[&str] = &[
    SCHEMA_METADATA_TABLE,
    "snapshots",
    "snapshot_files",
    "snapshot_deletions",
    "snapshot_heads",
    "content_objects",
    "semantic_embeddings",
    "file_objects",
    "file_object_items",
    "serving_lexical",
];

type PgPooledConnection = r2d2_postgres::r2d2::PooledConnection<PostgresConnectionManager<NoTls>>;

const CONTENT_OBJECT_BATCH_SIZE: usize = 5_000;
const FILE_OBJECT_ITEM_BATCH_SIZE: usize = 2_000;
const SNAPSHOT_FILE_BATCH_SIZE: usize = 2_000;
const SNAPSHOT_DELETION_BATCH_SIZE: usize = 5_000;
const SERVING_LEXICAL_BATCH_SIZE: usize = 2_000;
const SERVING_SEMANTIC_BATCH_SIZE: usize = 256;
const SEMANTIC_PUBLICATION_COMPLETE_PREFIX: &str = "semantic_publication_complete:";

/// The largest dimension pgvector 0.8.7 can build an HNSW index for.
///
/// Not the target dimension of any deployment: it is the extension's own limit, above which
/// exact search stays the only supported plan.
const SEMANTIC_HNSW_MAX_DIMENSION: i32 = 2000;

/// PostgreSQL's `NAMEDATALEN - 1`: identifiers are cut here, in the declaration and the lookup.
const POSTGRES_IDENTIFIER_LIMIT: usize = 63;

/// Readiness re-verification period. A successful check is trusted for this long, then
/// re-run, so the typed `StorageNotInitialized` / `SchemaVersionMismatch` errors still
/// surface (with bounded delay) if the schema is dropped or migrated mid-process — callers
/// branch on those exact error kinds and never treat them as retryable.
const STORAGE_READINESS_TTL: Duration = Duration::from_secs(60);

/// The environment knob that bounds one adapter's r2d2 pool.
pub const POSTGRES_POOL_MAX_ENV: &str = "BSL_SEARCH_PG_POOL_MAX";
const POSTGRES_POOL_MAX_DEFAULT: u32 = 4;
const POSTGRES_POOL_MAX_LIMIT: u32 = 16;

/// A value of [`POSTGRES_POOL_MAX_ENV`] outside the accepted range.
///
/// The message names the variable rather than the parsed value: an operator sees it
/// once at startup and has to find the knob, not the number they mistyped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostgresPoolMaxError;

impl std::fmt::Display for PostgresPoolMaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{POSTGRES_POOL_MAX_ENV} must be an integer in 1..=16")
    }
}

impl std::error::Error for PostgresPoolMaxError {}

/// `None` means the variable is absent and the default applies. A present but empty,
/// non-numeric, non-UTF-8 or out-of-range value is an error; silently falling back
/// would let a typo change capacity without a word.
pub fn parse_postgres_pool_max(value: Option<&OsStr>) -> Result<u32, PostgresPoolMaxError> {
    let Some(value) = value else {
        return Ok(POSTGRES_POOL_MAX_DEFAULT);
    };
    let text = value.to_str().ok_or(PostgresPoolMaxError)?.trim();
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(PostgresPoolMaxError);
    }
    text.parse::<u32>()
        .ok()
        .filter(|value| (1..=POSTGRES_POOL_MAX_LIMIT).contains(value))
        .ok_or(PostgresPoolMaxError)
}

/// The pool size this process applies to every adapter it builds.
///
/// Cached for the process lifetime, including the error: adapters are built lazily
/// by both corpora and by refreshes, and two of them must not disagree about the
/// limit because the environment changed between reads.
pub fn postgres_pool_max() -> Result<u32, SearchError> {
    static POOL_MAX: OnceLock<Result<u32, PostgresPoolMaxError>> = OnceLock::new();
    POOL_MAX
        .get_or_init(|| parse_postgres_pool_max(std::env::var_os(POSTGRES_POOL_MAX_ENV).as_deref()))
        .map_err(|error| SearchError::ExternalBaseline(error.to_string()))
}

/// How long the pool waits for a connection before a call fails.
///
/// Test builds give a pool aimed at port 1 50 ms: that is the endpoint the fixtures use for
/// "nothing listens", the pool retries its refusals for the whole budget, and the failure a
/// test waits for arrives after it either way. A pool aimed anywhere else — a fixture's own
/// listener included — keeps the production budget.
fn connection_timeout(config: &postgres::Config) -> std::time::Duration {
    #[cfg(any(test, feature = "test-seams"))]
    if config.get_ports().contains(&1) {
        return std::time::Duration::from_millis(50);
    }
    #[cfg(not(any(test, feature = "test-seams")))]
    let _ = config;
    std::time::Duration::from_secs(5)
}

#[derive(Debug, Clone)]
pub struct PostgresBaselineAdapter {
    config: ExternalBaselineConfig,
    schema: String,
    pool: Pool<PostgresConnectionManager<NoTls>>,
    storage_verified_at: Arc<Mutex<Option<Instant>>>,
    token_layout_claim: Option<(String, String)>,
}

impl PostgresBaselineAdapter {
    pub fn new(config: ExternalBaselineConfig) -> Result<Self, SearchError> {
        let schema = config.schema.clone().unwrap_or_else(|| "bsl_search".to_owned());
        validate_identifier(&schema)?;
        let pg_config = config.connection.parse().map_err(|err: postgres::Error| {
            SearchError::ExternalBaseline(format!("invalid connection string: {err}"))
        })?;
        let connection_timeout = connection_timeout(&pg_config);
        Self::with_pool_max(config, schema, pg_config, connection_timeout, postgres_pool_max()?)
    }

    fn with_pool_max(
        config: ExternalBaselineConfig,
        schema: String,
        pg_config: postgres::Config,
        connection_timeout: Duration,
        pool_max: u32,
    ) -> Result<Self, SearchError> {
        let manager = PostgresConnectionManager::new(pg_config, NoTls);
        let pool = Pool::builder()
            .max_size(pool_max)
            .connection_timeout(connection_timeout)
            .build_unchecked(manager);
        Ok(Self {
            config,
            schema,
            pool,
            storage_verified_at: Arc::new(Mutex::new(None)),
            token_layout_claim: None,
        })
    }

    pub fn config(&self) -> &ExternalBaselineConfig {
        &self.config
    }

    pub fn with_token_layout_claim(
        mut self,
        layout_version: impl Into<String>,
        claim: impl Into<String>,
    ) -> Result<Self, SearchError> {
        let layout_version = layout_version.into();
        let claim = claim.into();
        if layout_version != crate::token_policy::SEGMENTATION_VERSION || claim.trim().is_empty() {
            return Err(crate::EmbeddingFailure::new(
                crate::EmbeddingFailureCode::EmbeddingInvalidConfig,
            )
            .into());
        }
        if self.token_layout_claim.as_ref().is_some_and(|(version, configured)| {
            version.as_str() != layout_version || configured.as_str() != claim
        }) {
            return Err(crate::EmbeddingFailure::new(
                crate::EmbeddingFailureCode::EmbeddingInvalidConfig,
            )
            .into());
        }
        self.token_layout_claim = Some((layout_version, claim));
        if let Ok(mut verified_at) = self.storage_verified_at.lock() {
            *verified_at = None;
        }
        Ok(self)
    }

    pub fn ensure_token_layout_claim(
        &self,
        layout_version: &str,
        claim: &str,
    ) -> Result<(), SearchError> {
        if layout_version != crate::token_policy::SEGMENTATION_VERSION || claim.trim().is_empty() {
            return Err(crate::EmbeddingFailure::new(
                crate::EmbeddingFailureCode::EmbeddingInvalidConfig,
            )
            .into());
        }
        if !self.token_layout_claim.as_ref().is_some_and(|(version, configured)| {
            version.as_str() == layout_version && configured.as_str() == claim
        }) {
            return Err(crate::EmbeddingFailure::new(
                crate::EmbeddingFailureCode::EmbeddingInvalidConfig,
            )
            .into());
        }
        let mut client = self.connect()?;
        let mut tx = client.transaction()?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtext($1), hashtext('bsl-token-layout-claim'))",
            &[&self.schema],
        )?;
        let existing_claim = tx.query(
            &format!(
                "SELECT setting, value FROM {} WHERE setting = ANY($1)",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[&&[TOKEN_LAYOUT_VERSION_SETTING, TOKEN_LAYOUT_CLAIM_SETTING][..]],
        )?;
        if !existing_claim.is_empty() {
            let found = existing_claim
                .into_iter()
                .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
                .collect::<HashMap<_, _>>();
            if found.get(TOKEN_LAYOUT_VERSION_SETTING).map(String::as_str) != Some(layout_version)
                || found.get(TOKEN_LAYOUT_CLAIM_SETTING).map(String::as_str) != Some(claim)
                || !self.storage_table_exists(&mut tx, TOKEN_LAYOUT_PARTS_TABLE)?
            {
                return Err(SearchError::ExternalBaseline(
                    "token_layout_claim_mismatch: schema claim or companion table differs"
                        .to_owned(),
                ));
            }
            self.check_layout_claim_rows(&mut tx, Some((layout_version, claim)))?;
            tx.commit()?;
            return Ok(());
        }
        if self.storage_table_exists(&mut tx, TOKEN_LAYOUT_PARTS_TABLE)? {
            return Err(SearchError::ExternalBaseline(
                "token_layout_claim_mismatch: companion table exists without a claim".to_owned(),
            ));
        }
        if !self.storage_table_exists(&mut tx, "snapshots")? {
            return Err(SearchError::StorageNotInitialized { schema: self.schema.clone() });
        }
        let rows: i64 = tx
            .query_one(
                &format!(
                    "SELECT
                       (SELECT COUNT(*) FROM {}) +
                       (SELECT COUNT(*) FROM {}) +
                       (SELECT COUNT(*) FROM {}) +
                       (SELECT COUNT(*) FROM {}) +
                       (SELECT COUNT(*) FROM {}) +
                       (SELECT COUNT(*) FROM {})",
                    self.table("snapshots"),
                    self.table("file_objects"),
                    self.table("file_object_items"),
                    self.table("serving_lexical"),
                    self.table("content_objects"),
                    self.table("semantic_embeddings"),
                ),
                &[],
            )?
            .get(0);
        if rows != 0 {
            return Err(SearchError::ExternalBaseline(format!(
                "token_layout_claim_required: schema '{}' contains legacy rows and cannot be claimed",
                self.schema
            )));
        }
        tx.batch_execute(&format!(
            "CREATE TABLE {} (
                file_object_id TEXT NOT NULL REFERENCES {}(id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL,
                parent_symbol TEXT NOT NULL,
                byte_start BIGINT NOT NULL,
                byte_end BIGINT NOT NULL,
                parent_byte_start BIGINT NOT NULL,
                parent_byte_end BIGINT NOT NULL,
                part_index BIGINT NOT NULL,
                part_count BIGINT NOT NULL,
                PRIMARY KEY (file_object_id, ordinal),
                CHECK (byte_start >= parent_byte_start AND byte_end <= parent_byte_end),
                CHECK (byte_start < byte_end AND parent_byte_start < parent_byte_end),
                CHECK (part_index > 0 AND part_count >= part_index)
            )",
            self.table(TOKEN_LAYOUT_PARTS_TABLE),
            self.table("file_objects"),
        ))?;
        let insert = format!(
            "INSERT INTO {} (setting, value) VALUES ($1, $2)",
            self.table(SCHEMA_METADATA_TABLE)
        );
        tx.execute(&insert, &[&TOKEN_LAYOUT_VERSION_SETTING, &layout_version])?;
        tx.execute(&insert, &[&TOKEN_LAYOUT_CLAIM_SETTING, &claim])?;
        tx.commit()?;
        if let Ok(mut verified_at) = self.storage_verified_at.lock() {
            *verified_at = None;
        }
        Ok(())
    }

    fn check_layout_claim_rows(
        &self,
        client: &mut impl GenericClient,
        expected: Option<(&str, &str)>,
    ) -> Result<(), SearchError> {
        let rows = client.query(
            &format!(
                "SELECT setting, value FROM {} WHERE setting = ANY($1)",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[&&[TOKEN_LAYOUT_VERSION_SETTING, TOKEN_LAYOUT_CLAIM_SETTING][..]],
        )?;
        let found = rows
            .into_iter()
            .map(|row| (row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect::<HashMap<_, _>>();
        if found.len() == 1 {
            return Err(SearchError::ExternalBaseline(
                "token_layout_claim_missing: schema has only part of the layout claim".to_owned(),
            ));
        }
        let actual =
            found.get(TOKEN_LAYOUT_VERSION_SETTING).zip(found.get(TOKEN_LAYOUT_CLAIM_SETTING));
        let expected = expected.or(self
            .token_layout_claim
            .as_ref()
            .map(|(version, claim)| (version.as_str(), claim.as_str())));
        match (expected, actual) {
            (None, None) => {
                if self.storage_table_exists(client, TOKEN_LAYOUT_PARTS_TABLE)? {
                    return Err(SearchError::ExternalBaseline(
                        "token_layout_claim_mismatch: unclaimed schema has a companion parts table".to_owned(),
                    ));
                }
            }
            (None, Some(_)) => return Err(SearchError::ExternalBaseline(
                "token_layout_claim_mismatch: token-bound schema requires a configured layout claim".to_owned(),
            )),
            (Some(_), None) => return Err(SearchError::ExternalBaseline(
                "token_layout_claim_missing: token-bound schema has no complete layout claim".to_owned(),
            )),
            (Some((version, claim)), Some((actual_version, actual_claim))) => {
                if version != actual_version || claim != actual_claim
                    || !self.storage_table_exists(client, TOKEN_LAYOUT_PARTS_TABLE)?
                {
                    return Err(SearchError::ExternalBaseline(
                        "token_layout_claim_mismatch: schema claim or companion table differs".to_owned(),
                    ));
                }
                let incomplete: i64 = client
                    .query_one(
                        &format!(
                            "SELECT COUNT(*)
                             FROM {} foi
                             JOIN {} fo ON fo.id = foi.file_object_id
                             LEFT JOIN {} part
                               ON part.file_object_id = foi.file_object_id
                              AND part.ordinal = foi.ordinal
                             WHERE fo.collection = 'code' AND part.file_object_id IS NULL",
                            self.table("file_object_items"),
                            self.table("file_objects"),
                            self.table(TOKEN_LAYOUT_PARTS_TABLE),
                        ),
                        &[],
                    )?
                    .get(0);
                if incomplete != 0 {
                    return Err(SearchError::ExternalBaseline(
                        "token_layout_provenance_missing: code documents lack part metadata".to_owned(),
                    ));
                }
            }
        }
        Ok(())
    }

    fn connect(&self) -> Result<PgPooledConnection, SearchError> {
        self.pool.get().map_err(|err| {
            SearchError::named(
                pool_connection_reason_code(&err.to_string()),
                format!("failed to get pooled connection: {err}"),
            )
        })
    }

    fn table(&self, table: &str) -> String {
        format!("{}.{}", self.schema, table)
    }

    fn check_embedding_claim_model(&self, model_id: &str) -> Result<(), SearchError> {
        if self.token_layout_claim.as_ref().is_some_and(|(_, claim)| claim.as_str() != model_id) {
            return Err(SearchError::ExternalBaseline(
                "token_layout_claim_mismatch: embedding identity differs from configured layout"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn storage_table_exists(
        &self,
        client: &mut impl GenericClient,
        table_name: &str,
    ) -> Result<bool, SearchError> {
        Ok(client
            .query_opt(
                "SELECT 1 FROM information_schema.tables
                 WHERE table_schema = $1 AND table_name = $2
                 LIMIT 1",
                &[&self.schema, &table_name],
            )?
            .is_some())
    }

    fn lexical_serving_rows_exist(
        &self,
        client: &mut impl GenericClient,
        snapshot_id: &str,
        collection: Option<&str>,
    ) -> Result<bool, SearchError> {
        let mut sql =
            format!("SELECT 1 FROM {} WHERE snapshot_id = $1", self.table("serving_lexical"));
        let snapshot_id = snapshot_id.to_owned();
        let collection = collection.map(ToOwned::to_owned);
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> = vec![&snapshot_id];
        if let Some(collection) = collection.as_ref() {
            sql.push_str(&format!(" AND collection = ${}", params.len() + 1));
            params.push(collection);
        }
        sql.push_str(" LIMIT 1");
        Ok(client.query_opt(&sql, &params)?.is_some())
    }

    fn semantic_serving_rows_exist(
        &self,
        client: &mut impl GenericClient,
        snapshot_id: &str,
        model_id: &str,
        dimension: i32,
        collection: Option<&str>,
    ) -> Result<bool, SearchError> {
        let mut sql = format!(
            "SELECT 1 FROM {} WHERE snapshot_id = $1 AND model_id = $2 AND dimension = $3",
            self.table("serving_semantic")
        );
        let snapshot_id = snapshot_id.to_owned();
        let model_id = model_id.to_owned();
        let collection = collection.map(ToOwned::to_owned);
        let mut params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            vec![&snapshot_id, &model_id, &dimension];
        if let Some(collection) = collection.as_ref() {
            sql.push_str(&format!(" AND collection = ${}", params.len() + 1));
            params.push(collection);
        }
        sql.push_str(" LIMIT 1");
        Ok(client.query_opt(&sql, &params)?.is_some())
    }

    pub fn check_storage_readiness(&self) -> Result<(), SearchError> {
        // Nearly every public method starts with this check; without the TTL cache each
        // call pays information_schema roundtrips on the shared 4-connection pool.
        // Only success is cached — failures re-check on every call so `migrate_storage`
        // heals a not-ready schema without waiting out the TTL.
        if let Ok(verified_at) = self.storage_verified_at.lock() {
            if verified_at.is_some_and(|at| at.elapsed() < STORAGE_READINESS_TTL) {
                let mut client = self.connect()?;
                let expected = self
                    .token_layout_claim
                    .as_ref()
                    .map(|(version, claim)| (version.as_str(), claim.as_str()));
                self.check_layout_claim_rows(&mut *client, expected)?;
                return Ok(());
            }
        }

        let mut client = self.connect()?;
        let present_tables: i64 = client
            .query_one(
                "SELECT COUNT(DISTINCT table_name) FROM information_schema.tables
                 WHERE table_schema = $1 AND table_name = ANY($2)",
                &[&self.schema, &REQUIRED_STORAGE_TABLES],
            )?
            .get(0);
        if present_tables as usize != REQUIRED_STORAGE_TABLES.len() {
            return Err(SearchError::StorageNotInitialized { schema: self.schema.clone() });
        }

        let version = {
            let row = client.query_opt(
                &format!(
                    "SELECT value::INTEGER FROM {} WHERE setting = 'schema_version' LIMIT 1",
                    self.table(SCHEMA_METADATA_TABLE)
                ),
                &[],
            )?;
            row.map(|r| r.get::<_, i32>(0))
        };
        if let Some(version) = version {
            if !crate::error::accepts_schema_version(version) {
                return Err(SearchError::SchemaVersionMismatch {
                    expected: crate::error::SCHEMA_VERSION_CURRENT,
                    actual: Some(version),
                    schema: self.schema.clone(),
                });
            }
        } else {
            return Err(SearchError::StorageNotInitialized { schema: self.schema.clone() });
        }

        let expected = self
            .token_layout_claim
            .as_ref()
            .map(|(version, claim)| (version.as_str(), claim.as_str()));
        self.check_layout_claim_rows(&mut *client, expected)?;

        self.check_carriers_key_by_root(&mut client)?;

        if let Ok(mut verified_at) = self.storage_verified_at.lock() {
            *verified_at = Some(Instant::now());
        }
        Ok(())
    }

    /// Every mandatory carrier of file identity must have EXACTLY the key the migration builds.
    ///
    /// Membership of `root_id` alone would be too weak: a key of `(root_id)` contains it and
    /// still cannot tell two files apart, so the damage would surface as a duplicate-key error
    /// in the middle of a publish instead of as a named refusal before one. Asking for the exact
    /// composition costs the same query and answers the question the storage actually asks.
    ///
    /// Checking the presence of the COLUMN would be weaker still, and not in theory: after a
    /// failure between `DROP CONSTRAINT` and `ADD PRIMARY KEY` the column is there while the key
    /// is not. Migration through this build makes that unreachable, but readiness also answers
    /// for schemas brought to it by another hand.
    ///
    /// An OPTIONAL carrier is asked about only when it exists — and existence is asked directly.
    ///
    /// Not inferred from an empty key: the composition subquery yields NULL both for a table that
    /// is not there and for a table that is there with no primary key at all. Reading NULL as
    /// "absent" would wave through exactly the state described above, where a run died between
    /// `DROP CONSTRAINT` and `ADD PRIMARY KEY`.
    fn check_carriers_key_by_root(
        &self,
        client: &mut PgPooledConnection,
    ) -> Result<(), SearchError> {
        let carriers: Vec<&str> = ROOTED_CARRIER_KEYS.iter().map(|(table, _, _)| *table).collect();
        let rows = client.query(
            "SELECT carrier,
                    to_regclass($1 || '.' || carrier) IS NOT NULL,
                    (SELECT array_agg(a.attname::TEXT ORDER BY k.ord)
                       FROM pg_constraint c
                       CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
                       JOIN pg_attribute a
                         ON a.attrelid = c.conrelid AND a.attnum = k.attnum
                      WHERE c.contype = 'p'
                        AND c.conrelid = to_regclass($1 || '.' || carrier))
               FROM unnest($2::TEXT[]) AS carrier",
            &[&self.schema, &carriers.as_slice()],
        )?;

        let mut wrong = Vec::new();
        for row in rows {
            let carrier: String = row.get(0);
            let present: bool = row.get(1);
            let actual: Option<Vec<String>> = row.get(2);
            let Some((_, expected, obligation)) =
                ROOTED_CARRIER_KEYS.iter().find(|(table, _, _)| *table == carrier)
            else {
                continue;
            };
            if !present && *obligation == CarrierObligation::Optional {
                continue;
            }
            let matches = actual.as_ref().is_some_and(|columns| {
                columns.iter().map(String::as_str).eq(expected.iter().copied())
            });
            if !matches {
                wrong.push(format!(
                    "{carrier} keyed by {}",
                    actual
                        .map(|columns| columns.join(", "))
                        .unwrap_or_else(|| "nothing".to_owned())
                ));
            }
        }

        if wrong.is_empty() {
            return Ok(());
        }
        Err(SearchError::StorageNotInitialized {
            schema: format!("{}; wrong key on {}", self.schema, wrong.join("; ")),
        })
    }

    pub fn get_schema_version(&self) -> Result<Option<i32>, SearchError> {
        let mut client = self.connect()?;
        let row = client.query_opt(
            &format!(
                "SELECT value::INTEGER FROM {} WHERE setting = 'schema_version' LIMIT 1",
                self.table(SCHEMA_METADATA_TABLE)
            ),
            &[],
        )?;
        Ok(row.map(|r| r.get::<_, i32>(0)))
    }

    fn write_schema_version(&self, tx: &mut Transaction<'_>) -> Result<(), SearchError> {
        let schema_version = crate::error::SCHEMA_VERSION_CURRENT.to_string();
        tx.execute(
            &format!(
                "INSERT INTO {} (setting, value)
                 VALUES ('schema_version', $1::TEXT)
                 ON CONFLICT (setting) DO UPDATE SET value = EXCLUDED.value",
                self.table(SCHEMA_METADATA_TABLE),
            ),
            &[&schema_version],
        )?;
        Ok(())
    }

    pub fn read_embedding_identity(&self) -> Result<Option<(String, usize)>, SearchError> {
        let mut client = self.connect()?;
        read_embedding_identity_in(&mut *client, self)
    }

    pub fn ensure_embedding_identity(
        &self,
        model_id: &str,
        dimension: usize,
    ) -> Result<(), SearchError> {
        self.check_embedding_claim_model(model_id)?;
        self.check_storage_readiness()?;
        let mut client = self.connect()?;
        self.ensure_embedding_identity_in(&mut client, model_id, dimension)
    }

    /// The claim itself, on a caller-owned session.
    ///
    /// Admin migration must claim through its own connection: a second pooled connection would
    /// wait on the session advisory lock the admin path already holds.
    fn ensure_embedding_identity_in(
        &self,
        client: &mut postgres::Client,
        model_id: &str,
        dimension: usize,
    ) -> Result<(), SearchError> {
        let mut tx = client.transaction()?;
        // Claim the identity if unset, atomically. `DO NOTHING` (not `DO UPDATE`) means
        // the first writer wins; a concurrent first publish blocks on the row lock and,
        // once the winner commits, its own insert becomes a no-op. The read-back below
        // therefore reflects the single committed identity for every writer, so two racing
        // first publishes with different models can't both succeed.
        let claim = format!(
            "INSERT INTO {} (setting, value)
             VALUES ($1, $2)
             ON CONFLICT (setting) DO NOTHING",
            self.table(SCHEMA_METADATA_TABLE)
        );
        tx.execute(&claim, &[&EMBEDDING_MODEL_SETTING, &model_id])?;
        tx.execute(&claim, &[&EMBEDDING_DIMENSION_SETTING, &dimension.to_string()])?;

        let recorded_model: String = tx
            .query_one(
                &format!(
                    "SELECT value FROM {} WHERE setting = $1",
                    self.table(SCHEMA_METADATA_TABLE)
                ),
                &[&EMBEDDING_MODEL_SETTING],
            )?
            .get(0);
        let recorded_dimension: i32 = tx
            .query_one(
                &format!(
                    "SELECT value::INTEGER FROM {} WHERE setting = $1",
                    self.table(SCHEMA_METADATA_TABLE)
                ),
                &[&EMBEDDING_DIMENSION_SETTING],
            )?
            .get(0);
        tx.commit()?;

        let recorded_dimension = recorded_dimension as usize;
        if recorded_model != model_id || recorded_dimension != dimension {
            let schema = &self.schema;
            return Err(SearchError::ExternalBaseline(format!(
                "embedding identity mismatch for schema '{schema}': baseline uses \
                 model '{recorded_model}' (dim {recorded_dimension}); refusing to publish with \
                 model '{model_id}' (dim {dimension}). A shared baseline must use one \
                 embedding model."
            )));
        }
        Ok(())
    }

    fn snapshot_row_to_model(row: Row) -> Snapshot {
        let corpus = CorpusId::from_storage(row.get::<_, String>("corpus"));
        let mut snapshot = Snapshot::new(row.get::<_, String>("id"), corpus);
        snapshot.fingerprint = row.get("fingerprint");
        snapshot.parent_id =
            row.get::<_, Option<String>>("parent_snapshot_id").map(crate::SnapshotId::new);
        snapshot
    }

    fn latest_snapshot_query(&self, with_filter: &str) -> String {
        format!(
            "SELECT s.id, s.corpus, s.fingerprint, s.parent_snapshot_id
             FROM {} s
             WHERE {}
             ORDER BY s.created_at DESC
             LIMIT 1",
            self.table("snapshots"),
            with_filter,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        connection_timeout, effective_snapshot_summary, effective_snapshot_totals_batch,
        file_object_id_for, fingerprint_file_documents, fold_visible_files,
        group_documents_by_file, load_snapshot_catalog, materialize_visible_snapshot_file_map,
        materialize_visible_snapshot_files, parse_postgres_pool_max, postgres_pool_max,
        semantic_publication_complete, semantic_publish_phase_count, semantic_publish_plan,
        semantic_publish_strategy, unique_content_object_rows, AdminIdentity, CarrierObligation,
        ContentObjectRow, EffectiveSnapshotSummary, MetadataIdentity, PgPooledConnection,
        PostgresBaselineAdapter, PostgresPoolMaxError, SemanticHnswMode, SemanticHnswOptions,
        SemanticHnswOutcome, SemanticHnswReport, SemanticPublishPlan, SemanticPublishStrategy,
        VisibleFileKey, VisibleSnapshotFile, MAP_READ_STATEMENTS, POSTGRES_IDENTIFIER_LIMIT,
        POSTGRES_POOL_MAX_ENV, ROOTED_CARRIER_KEYS, SEMANTIC_HNSW_MAX_DIMENSION,
        TOKEN_LAYOUT_PARTS_TABLE,
    };
    use crate::domain::{
        CorpusId, ExternalBaselineConfig, Snapshot, SnapshotPublishMetadata, SourceSpan,
    };
    use crate::external_baseline::BaselineCollectionRecord;
    use crate::ports::{
        BaselineLexicalSearch, BaselineSemanticSearch, SnapshotCatalog, SnapshotContentStore,
        SnapshotPublisher, WorkspaceBaselineManifestStore,
    };
    use crate::workspace_roots::CONFIGURATION_ROOT_ID;
    use crate::{BaselineRef, IndexedDocument};
    use std::collections::HashMap;
    use std::time::Duration;

    /// A rolling upgrade serves version 3 until `admin migrate` writes 4, and nothing else.
    ///
    /// The boundary is deliberate in both directions: 2 needs the structural migration, 5 came
    /// from a build that knows more than this one does.
    #[test]
    fn accepted_schema_versions_are_three_and_four() {
        assert!(!crate::error::accepts_schema_version(2));
        assert!(crate::error::accepts_schema_version(3));
        assert!(crate::error::accepts_schema_version(4));
        assert!(!crate::error::accepts_schema_version(5));
        assert_eq!(crate::error::SCHEMA_VERSION_MIN_SUPPORTED, 3);
        assert_eq!(crate::error::SCHEMA_VERSION_CURRENT, 4);
    }

    #[test]
    fn foreign_absolute_root_ids_are_refused_without_a_connection() {
        let portable = indexed_document("code", "Module.bsl", "Module", 1, "h", "t");
        for root in ["", ".", "src/cfe/One"] {
            let document = IndexedDocument { root_id: root.into(), ..portable.clone() };
            super::ensure_the_roots_mean_the_same_elsewhere(&[document]).unwrap();
        }
        for root in [
            "/srv/extensions/One",
            r"\extensions\One",
            "C:/extensions/One",
            r"C:\extensions\One",
            r"\\server\share\One",
            r"\\?\C:\extensions\One",
        ] {
            let document = IndexedDocument { root_id: root.into(), ..portable.clone() };
            let error = super::ensure_the_roots_mean_the_same_elsewhere(&[document]).unwrap_err();
            assert_eq!(error.reason_code(), Some("root_id_not_portable"), "{root:?}: {error}");
        }
    }

    /// Two facts hold this file together, and neither is visible from where the other lives.
    ///
    /// The garbage collector rebuilds the set of live embedding keys from `snapshot_files.path`
    /// with no root at all (`collect_active_embedding_keys`), and that is CORRECT only because
    /// the embedding key ignores the root by construction. Fold the root into the key recipe
    /// and the collector starts calling live vectors orphans — silently, and the payment is
    /// their deletion.
    ///
    /// So the recipe is pinned here too, next to the storage that depends on it, and not only
    /// in `document.rs` where it is written.
    #[test]
    fn the_serving_side_key_recipe_ignores_the_root() {
        // The helper removes every `#[cfg(test)]` element rather than cutting at the first one,
        // and normalises the checkout's line endings.
        let production = test_utils::production_source::production_source(include_str!(
            "postgres/visibility.rs"
        ));
        let recipe = production
            .split_once("fn semantic_key_for_semantic_row")
            .expect("the serving-side key recomputation moved; this gate scans what it can find")
            .1;
        let recipe = recipe
            .split_once("\n}\n")
            .map(|(body, _)| body)
            .expect("semantic_key_for_semantic_row closes");

        assert!(
            !recipe.contains("root_id"),
            "recomputing a stored row's embedding key must not read the root: the collector \
             that decides which vectors are live cannot see it, and would delete what it \
             cannot match"
        );
    }

    /// Whether an id is refused is a fact about its spelling, not about the host running this.
    ///
    /// Judged through the public gate, so the table holds if the predicate behind it is
    /// renamed. The accepted rows include the near misses a drive-letter check could get
    /// wrong: a single-letter directory, and a colon that is not at the start.
    #[test]
    fn a_root_id_is_refused_by_its_own_spelling_on_every_host() {
        let refused = [
            "/srv/extensions/Расш",
            "C:/Users/x",
            "c:\\Users\\x",
            "\\\\server\\share",
            "//?/C:/Users/x",
        ];
        let accepted = ["src/cfe/Расш", "cfe/one", ".", "c", "c/d", "ab:c", "cfe/one:two"];
        for id in refused {
            assert!(
                super::ensure_the_roots_mean_the_same_elsewhere(&[document_under(id)]).is_err(),
                "{id:?} names an absolute place and must be refused"
            );
        }
        for id in accepted {
            assert!(
                super::ensure_the_roots_mean_the_same_elsewhere(&[document_under(id)]).is_ok(),
                "{id:?} is relative and must be accepted"
            );
        }
    }

    /// The refusal names every offending id and only those.
    #[test]
    fn the_refusal_names_each_unportable_root_and_a_clean_set_passes() {
        let documents = [
            document_under("src/cfe/Расш"),
            document_under("/srv/extensions/Расш"),
            document_under("C:/Users/x"),
            document_under("/srv/extensions/Расш"),
        ];
        let text =
            super::ensure_the_roots_mean_the_same_elsewhere(&documents).unwrap_err().to_string();
        assert!(text.contains("root_id_not_portable"), "{text}");
        assert!(text.contains("/srv/extensions/Расш"), "{text}");
        assert!(text.contains("C:/Users/x"), "{text}");
        assert!(!text.contains("src/cfe/Расш"), "a portable id is not blamed: {text}");

        assert!(super::ensure_the_roots_mean_the_same_elsewhere(&[
            document_under("src/cfe/Расш"),
            document_under(""),
        ])
        .is_ok());
    }

    fn document_under(root_id: &str) -> IndexedDocument {
        IndexedDocument {
            root_id: root_id.to_owned(),
            ..indexed_document("code", "CommonModules/Общий/Ext/Module.bsl", "Общий", 1, "h", "t")
        }
    }

    /// A root identified by an absolute path is refused before the adapter reaches the database.
    ///
    /// Observed against an address nothing listens on: an implementation that stored first and
    /// refused afterwards would have to connect, and there is no connection to be had. The
    /// positive control is the same call with a workspace-relative root, which must get past the
    /// refusal and fail on the network — without it the assertion holds under any error at all.
    #[test]
    fn a_root_named_by_an_absolute_path_is_refused_before_the_connection() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();
        let snapshot = Snapshot::new("snap-1", CorpusId::WorkspaceCode);
        let metadata = SnapshotPublishMetadata::default();
        let portable = IndexedDocument {
            root_id: "src/cfe/Расш".to_owned(),
            ..indexed_document("code", "CommonModules/Общий/Ext/Module.bsl", "Общий", 1, "h", "t")
        };
        let outside =
            IndexedDocument { root_id: "/srv/extensions/Расш".to_owned(), ..portable.clone() };

        let refused = adapter
            .publish_snapshot(&snapshot, &metadata, std::slice::from_ref(&outside))
            .unwrap_err();
        assert_eq!(
            refused.reason_code(),
            Some("root_id_not_portable"),
            "the refusal must be named, and named before any connection: {refused}"
        );
        assert!(
            !refused.to_string().contains("connection"),
            "refusing after connecting means the identity already reached the wire: {refused}"
        );

        let reached_the_network = adapter
            .publish_snapshot(&snapshot, &metadata, std::slice::from_ref(&portable))
            .unwrap_err()
            .to_string();
        assert!(
            reached_the_network.contains("connection"),
            "positive control: a root inside the project must get past the refusal: \
             {reached_the_network}"
        );
    }

    /// A file is a `(collection, root_id, path)`, so the same relative path under two roots is
    /// two files with two fingerprints — not one file whose chunks got merged.
    #[test]
    fn two_roots_sharing_a_relative_path_are_two_published_files() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let configuration =
            indexed_document("code", PATH, "Общий", 1, "hash-конфигурации", "текст");
        let extension = IndexedDocument {
            root_id: "Расш".to_owned(),
            content_hash: "hash-расширения".to_owned(),
            ..configuration.clone()
        };

        let groups = group_documents_by_file(&[configuration, extension]);

        assert_eq!(
            groups.iter().map(|group| group.root_id.as_str()).collect::<Vec<_>>(),
            vec![CONFIGURATION_ROOT_ID, "Расш"],
            "merging them would publish one row holding the chunks of two different files"
        );
    }

    fn deletion_key(root_id: &str, path: &str) -> VisibleFileKey {
        visible_file(root_id, path).key()
    }

    fn visible_file(root_id: &str, path: &str) -> VisibleSnapshotFile {
        VisibleSnapshotFile {
            collection: "code".to_owned(),
            root_id: root_id.to_owned(),
            path: path.to_owned(),
            file_fingerprint: format!("fp-{root_id}-{path}"),
            document_count: 1,
            file_object_id: format!("obj-{root_id}-{path}"),
        }
    }

    /// The whole visibility rule in one place: a deletion recorded by a child shadows the
    /// ancestor's file under the SAME key — and an extension's file is not the
    /// configuration's, however identical their relative paths look.
    #[test]
    fn a_deletion_shadows_only_its_own_root() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let ancestry = vec!["child".to_owned(), "parent".to_owned()];
        let mut files = HashMap::from([(
            "parent".to_owned(),
            vec![visible_file(CONFIGURATION_ROOT_ID, PATH), visible_file("Расш", PATH)],
        )]);
        let mut deletions = HashMap::from([("child".to_owned(), vec![deletion_key("Расш", PATH)])]);

        let visible = fold_visible_files(&ancestry, &mut files, &mut deletions);

        assert_eq!(
            visible.values().map(|file| file.root_id.as_str()).collect::<Vec<_>>(),
            vec![CONFIGURATION_ROOT_ID],
            "deleting the extension's file must leave the configuration's alone: they are two \
             different files that merely share a relative path"
        );
    }

    /// The positive control for the rule above: without it, an implementation that shadows
    /// nothing at all passes just as well.
    #[test]
    fn a_deletion_shadows_the_file_of_its_own_root() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let ancestry = vec!["child".to_owned(), "parent".to_owned()];
        let mut files = HashMap::from([(
            "parent".to_owned(),
            vec![visible_file(CONFIGURATION_ROOT_ID, PATH), visible_file("Расш", PATH)],
        )]);
        let mut deletions =
            HashMap::from([("child".to_owned(), vec![deletion_key(CONFIGURATION_ROOT_ID, PATH)])]);

        let visible = fold_visible_files(&ancestry, &mut files, &mut deletions);

        assert_eq!(
            visible.values().map(|file| file.root_id.as_str()).collect::<Vec<_>>(),
            vec!["Расш"],
            "a deletion must still shadow the file it names"
        );
    }

    /// The other half of the rule, and the half no deletion takes part in: with the same key
    /// published twice, the row closer to the child wins. An ancestor's row is an older
    /// publication of that same file, so serving it would hand out a fingerprint and a file
    /// object the corpus has already replaced.
    #[test]
    fn the_file_closer_to_the_child_wins_over_its_ancestors() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let ancestry = vec!["child".to_owned(), "parent".to_owned()];
        let republished = VisibleSnapshotFile {
            file_fingerprint: "fp-republished".to_owned(),
            ..visible_file(CONFIGURATION_ROOT_ID, PATH)
        };
        let mut files = HashMap::from([
            ("child".to_owned(), vec![republished]),
            ("parent".to_owned(), vec![visible_file(CONFIGURATION_ROOT_ID, PATH)]),
        ]);
        let mut deletions = HashMap::new();

        let visible = fold_visible_files(&ancestry, &mut files, &mut deletions);

        assert_eq!(
            visible.values().map(|file| file.file_fingerprint.as_str()).collect::<Vec<_>>(),
            vec!["fp-republished"],
            "the ancestor's row must not overwrite the republished file: ancestry is walked \
             child-first precisely so the newest publication of a key is the visible one"
        );
    }

    /// Every carrier of file identity keys it by the root, and none still declares the key
    /// without it.
    ///
    /// Both the carriers and the expected keys come from `ROOTED_CARRIER_KEYS`, so a carrier
    /// added there is covered by the act of declaring it. A hand-written copy of the list here
    /// would be the second answer the constant's own doc warns about — and the one nobody looks
    /// at is the one that stays wrong.
    ///
    /// The optional carrier's `CREATE TABLE` lives in the tolerant half of the migration, so both
    /// halves are searched; what must be in the mandatory half for every carrier is the backfill
    /// and the key, because those are what an ALREADY created schema needs.
    #[test]
    fn every_carrier_keys_the_file_by_its_root() {
        let adapter =
            PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres("postgres://example"))
                .unwrap();
        let mandatory = adapter.ensure_schema_statements();
        let mut statements = mandatory.clone();
        statements.extend(adapter.pgvector_schema_statements());

        for (table, columns, _) in ROOTED_CARRIER_KEYS {
            let qualified = adapter.table(table);
            let owned: Vec<&String> =
                statements.iter().filter(|statement| statement.contains(&qualified)).collect();
            assert!(!owned.is_empty(), "no statement mentions {qualified}");

            let expected_key = format!("PRIMARY KEY ({})", columns.join(", "));
            assert!(
                owned.iter().any(|statement| statement.contains(&expected_key)),
                "{table} must declare {expected_key}"
            );

            let rootless: Vec<&str> =
                columns.iter().copied().filter(|column| *column != "root_id").collect();
            let rootless_key = format!("PRIMARY KEY ({})", rootless.join(", "));
            assert!(
                !owned.iter().any(|statement| statement.contains(&rootless_key)),
                "{table} still declares {rootless_key}, so two roots collapse into one row"
            );

            let backfill = mandatory
                .iter()
                .position(|statement| {
                    statement.contains(&qualified)
                        && statement.contains("ADD COLUMN IF NOT EXISTS root_id")
                })
                .unwrap_or_else(|| {
                    panic!("{table} must gain root_id on schemas that predate roots")
                });

            // And it must come before everything that KEYS by the root without creating it —
            // the primary key and the indexes. Those fail outright on a schema where the column
            // does not exist yet, taking the whole migration down with them; presence alone is
            // green for a statement list in any order. `CREATE TABLE` is exempt because it
            // declares the column in the same breath.
            // The backfill must belong to THIS carrier alone. Merge the carriers back into one
            // script and every check above is satisfied by some other carrier's text — the exact
            // blindness this gate was rewritten to remove, and nothing else would notice it.
            for other in ROOTED_CARRIER_KEYS
                .iter()
                .map(|(other, _, _)| adapter.table(other))
                .filter(|other| *other != qualified)
            {
                assert!(
                    !mandatory[backfill].contains(&other),
                    "{table}'s backfill also names {other}: one script for several carriers makes \
                     every carrier's check pass on another's text"
                );
            }

            let keyed_by_root = mandatory.iter().enumerate().filter(|(position, statement)| {
                *position != backfill
                    && statement.contains(&qualified)
                    && statement.contains("root_id")
                    && !statement.contains("CREATE TABLE")
            });
            for (position, statement) in keyed_by_root {
                assert!(
                    position > backfill,
                    "{table} is keyed by root_id before the column is added, at statement \
                     {position} against a backfill at {backfill}: {statement}"
                );
            }
        }
    }

    #[test]
    fn defaults_to_bsl_search_schema() {
        let adapter =
            PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres("postgres://example"))
                .unwrap();

        assert_eq!(adapter.config().schema, None);
        assert_eq!(adapter.table("snapshots"), "bsl_search.snapshots");
        assert!(adapter.token_layout_claim.is_none());
    }

    #[test]
    fn companion_layout_is_opt_in_and_not_part_of_legacy_migration() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("layout_test"),
        )
        .unwrap();
        assert!(adapter
            .ensure_schema_statements()
            .iter()
            .all(|statement| !statement.contains(TOKEN_LAYOUT_PARTS_TABLE)));

        let configured = adapter
            .with_token_layout_claim(crate::token_policy::SEGMENTATION_VERSION, "frozen-claim")
            .unwrap();
        assert_eq!(
            configured
                .token_layout_claim
                .as_ref()
                .map(|(version, claim)| (version.as_str(), claim.as_str())),
            Some((crate::token_policy::SEGMENTATION_VERSION, "frozen-claim"))
        );
        assert!(configured.with_token_layout_claim("unknown-layout", "frozen-claim").is_err());
    }

    #[test]
    fn schema_validation_rejects_invalid_identifier() {
        let error = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bad-schema"),
        )
        .unwrap_err();

        assert!(error.to_string().contains("invalid postgres schema"));
    }

    #[test]
    fn connection_errors_surface_from_runtime_queries() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();
        let baseline = BaselineRef::for_snapshot(CorpusId::WorkspaceCode, "snapshot-1");

        let error = adapter.resolve_baseline(&baseline).unwrap_err();
        assert!(error.to_string().contains("connection"));
    }

    #[test]
    fn connection_errors_surface_from_storage_migration() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let error = adapter.migrate_storage().unwrap_err();
        assert!(error.to_string().contains("connection"));
    }

    #[test]
    fn connection_errors_surface_from_baseline_lexical_search() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let error = adapter.lexical_search_baseline("snapshot-1", "Найти", None, 10).unwrap_err();
        assert!(error.to_string().contains("connection"));
    }

    #[test]
    fn lexical_search_returns_empty_for_blank_query() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let result = adapter.lexical_search_baseline("snapshot-1", "", None, 10).unwrap();
        assert!(result.is_empty());

        let result = adapter.lexical_search_baseline("snapshot-1", "   ", None, 10).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn semantic_search_returns_empty_for_empty_embedding() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let result =
            adapter.semantic_search_baseline("snapshot-1", &[], "model-1", 1024, None, 10).unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn connection_errors_surface_from_semantic_search() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let error = adapter
            .semantic_search_baseline("snapshot-1", &[0.1, 0.2, 0.3], "model-1", 3, None, 10)
            .unwrap_err();
        assert!(error.to_string().contains("connection"));
    }

    #[test]
    fn semantic_publish_phase_count_matches_strategy() {
        assert_eq!(semantic_publish_phase_count(&SemanticPublishStrategy::CurrentSnapshotOnly), 2);
        assert_eq!(semantic_publish_phase_count(&SemanticPublishStrategy::FullRebuild), 2);
        assert_eq!(
            semantic_publish_phase_count(&SemanticPublishStrategy::IncrementalFromParent {
                parent_snapshot_id: "parent-1".to_owned()
            }),
            3
        );
    }

    #[test]
    fn semantic_publish_strategy_exposes_parent_snapshot_id_only_for_incremental_reuse() {
        assert_eq!(SemanticPublishStrategy::CurrentSnapshotOnly.parent_snapshot_id(), None);
        assert_eq!(SemanticPublishStrategy::FullRebuild.parent_snapshot_id(), None);
        assert_eq!(
            SemanticPublishStrategy::IncrementalFromParent {
                parent_snapshot_id: "parent-1".to_owned()
            }
            .parent_snapshot_id(),
            Some("parent-1")
        );
    }

    #[test]
    fn semantic_publish_requires_completion_marker_for_parent_reuse() {
        assert_eq!(
            semantic_publish_strategy(Some("parent-1".to_owned()), false),
            SemanticPublishStrategy::FullRebuild
        );
        assert_eq!(
            semantic_publish_strategy(Some("parent-1".to_owned()), true),
            SemanticPublishStrategy::IncrementalFromParent {
                parent_snapshot_id: "parent-1".to_owned()
            }
        );
    }

    #[test]
    fn semantic_publish_plan_tracks_changed_and_deleted_paths_for_incremental_reuse() {
        let plan = semantic_publish_plan(
            Some("parent-1".to_owned()),
            true,
            &[
                visible_snapshot_file("code", "src/New.bsl"),
                visible_snapshot_file("code", "src/Renamed.bsl"),
            ],
            &[("code".to_owned(), CONFIGURATION_ROOT_ID.to_owned(), "src/Old.bsl".to_owned())],
        );

        assert_eq!(
            plan,
            SemanticPublishPlan {
                strategy: SemanticPublishStrategy::IncrementalFromParent {
                    parent_snapshot_id: "parent-1".to_owned()
                },
                changed_paths: [
                    ("code".to_owned(), CONFIGURATION_ROOT_ID.to_owned(), "src/New.bsl".to_owned()),
                    (
                        "code".to_owned(),
                        CONFIGURATION_ROOT_ID.to_owned(),
                        "src/Renamed.bsl".to_owned()
                    )
                ]
                .into_iter()
                .collect(),
                deleted_paths: [(
                    "code".to_owned(),
                    CONFIGURATION_ROOT_ID.to_owned(),
                    "src/Old.bsl".to_owned()
                )]
                .into_iter()
                .collect(),
            }
        );
    }

    /// One relative path under two roots is TWO files on both sides of the plan.
    ///
    /// An extension repeats the configuration's layout, so this is the ordinary shape of a
    /// project with extensions rather than an edge case. Both halves are asserted: each is
    /// reported to the operator separately, and a key that keeps the root on the changed side
    /// while losing it on the deleted side is green in every other test here.
    #[test]
    fn one_path_under_two_roots_counts_as_two_files_on_both_sides_of_the_plan() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let plan = semantic_publish_plan(
            Some("parent-1".to_owned()),
            true,
            &[
                rooted_visible_snapshot_file("code", CONFIGURATION_ROOT_ID, PATH),
                rooted_visible_snapshot_file("code", "Расш", PATH),
            ],
            &[
                ("code".to_owned(), CONFIGURATION_ROOT_ID.to_owned(), "src/Gone.bsl".to_owned()),
                ("code".to_owned(), "Расш".to_owned(), "src/Gone.bsl".to_owned()),
            ],
        );

        assert_eq!(
            plan.changed_paths.len(),
            2,
            "two roots sharing one relative path are two changed files: {:?}",
            plan.changed_paths
        );
        assert_eq!(
            plan.deleted_paths.len(),
            2,
            "and two deletions, which the operator is told about separately: {:?}",
            plan.deleted_paths
        );
    }

    #[test]
    fn semantic_publish_plan_falls_back_to_full_rebuild_without_parent_marker() {
        let plan = semantic_publish_plan(
            Some("parent-1".to_owned()),
            false,
            &[visible_snapshot_file("code", "src/Changed.bsl")],
            &[("code".to_owned(), CONFIGURATION_ROOT_ID.to_owned(), "src/Deleted.bsl".to_owned())],
        );

        assert_eq!(plan.strategy, SemanticPublishStrategy::FullRebuild);
        assert_eq!(plan.changed_paths.len(), 1);
        assert_eq!(plan.deleted_paths.len(), 1);
    }

    #[test]
    fn semantic_publish_uses_current_snapshot_only_without_parent() {
        assert_eq!(
            semantic_publish_strategy(None, false),
            SemanticPublishStrategy::CurrentSnapshotOnly
        );
    }

    #[test]
    fn unique_content_object_rows_deduplicates_repeated_hashes() {
        let rows = vec![
            ContentObjectRow { content_hash: "hash-a".to_owned(), text: "text-a".to_owned() },
            ContentObjectRow { content_hash: "hash-a".to_owned(), text: "text-a".to_owned() },
            ContentObjectRow { content_hash: "hash-b".to_owned(), text: "text-b".to_owned() },
        ];

        let unique_rows = unique_content_object_rows(&rows).unwrap();

        assert_eq!(unique_rows.len(), 2);
        assert_eq!(unique_rows[0].content_hash, "hash-a");
        assert_eq!(unique_rows[1].content_hash, "hash-b");
    }

    #[test]
    fn unique_content_object_rows_rejects_conflicting_text_for_same_hash() {
        let rows = vec![
            ContentObjectRow { content_hash: "hash-a".to_owned(), text: "text-a".to_owned() },
            ContentObjectRow { content_hash: "hash-a".to_owned(), text: "text-b".to_owned() },
        ];

        let error = unique_content_object_rows(&rows).unwrap_err();

        assert!(error.to_string().contains("content hash collision within publish batch"));
    }

    #[test]
    fn group_documents_by_file_merges_same_path_and_sorts_chunks() {
        let documents = vec![
            indexed_document("code", "src/A.bsl", "B", 20, "hash-b", "text-b"),
            indexed_document("code", "src/A.bsl", "A", 10, "hash-a", "text-a"),
            indexed_document("code", "src/B.bsl", "C", 5, "hash-c", "text-c"),
        ];

        let groups = group_documents_by_file(&documents);

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].collection, "code");
        assert_eq!(groups[0].path, "src/A.bsl");
        assert_eq!(groups[0].documents.len(), 2);
        assert_eq!(groups[0].documents[0].symbol_name, "A");
        assert_eq!(groups[0].documents[1].symbol_name, "B");
    }

    #[test]
    fn file_fingerprint_changes_when_chunk_content_changes() {
        let documents = vec![indexed_document("code", "src/A.bsl", "A", 10, "hash-a", "text-a")];
        let changed =
            vec![indexed_document("code", "src/A.bsl", "A", 10, "hash-a", "changed-text")];

        assert_ne!(fingerprint_file_documents(&documents), fingerprint_file_documents(&changed));
    }

    #[test]
    fn file_fingerprint_changes_when_source_part_provenance_changes() {
        let mut document = indexed_document("code", "src/A.bsl", "A", 10, "hash-a", "text-a");
        document.source_span = Some(SourceSpan {
            parent_symbol: "A".to_owned(),
            byte_start: 10,
            byte_end: 20,
            parent_byte_start: 10,
            parent_byte_end: 20,
            part_index: 1,
            part_count: 1,
        });
        let original = fingerprint_file_documents(std::slice::from_ref(&document));
        document.source_span.as_mut().unwrap().parent_symbol = "renamed".to_owned();
        assert_ne!(original, fingerprint_file_documents(&[document]));
    }

    #[test]
    fn file_fingerprint_preserves_legacy_graph_context_recipe() {
        const NO_CONTEXT: &str = "de50ce142750232ee9a57e75f9fe9bb483b596deec09dedea9a0c29c69007b01";
        const WITH_CONTEXT: &str =
            "75f07ad2e7b8dd93e20110ceeb47e9e75cf387943d361f0d674c3c61893025f1";
        let document = indexed_document("code", "src/A.bsl", "A", 10, "hash-a", "text-a");
        let no_context = fingerprint_file_documents(std::slice::from_ref(&document));
        let mut with_context = document;
        with_context.graph_context = Some("Calls: B".to_owned());
        let with_context = fingerprint_file_documents(&[with_context]);
        assert_eq!(no_context, NO_CONTEXT);
        assert_eq!(with_context, WITH_CONTEXT);
    }

    /// The manifest carries the fingerprint computed here, and the working-tree
    /// side recomputes its own to decide whether a file differs from the
    /// baseline. Disagreeing recipes make every file read as locally changed,
    /// so the whole corpus lives as an overlay delta.
    ///
    /// The expected value is pinned from THIS side. Published manifests were
    /// computed with this recipe, so it is the one that cannot move; a check
    /// that merely compared the two live functions would be satisfied just as
    /// well by changing the publisher, which would leave every published
    /// manifest mismatched and this check green.
    #[test]
    fn the_working_tree_recipe_reproduces_the_published_fingerprint() {
        const PUBLISHED: &str = "4e5ca8d990e5af2764397a6700dc0e46f66141881870dcf946a0829a334e3804";
        let rel_path = "CommonModules/Модуль/Ext/Module.bsl";
        let content = "Процедура Первая() Экспорт\nКонецПроцедуры\n\n\
                       Функция Вторая() Экспорт\n\tВозврат 1;\nКонецФункции\n";
        // Built through the shared chunk→document builder the overlay uses, so
        // the two recipes are fed the very same documents and only the recipes
        // themselves are under test.
        let documents: Vec<IndexedDocument> = code_chunk::Chunker::chunk(content)
            .iter()
            .map(|chunk| {
                crate::document::indexed_document_for_chunk(
                    &crate::FileKey::configuration(rel_path),
                    chunk,
                    content,
                    None,
                )
                .0
            })
            .collect();
        assert!(documents.len() > 1, "the fixture must exercise more than one chunk");

        assert_eq!(
            fingerprint_file_documents(&documents),
            PUBLISHED,
            "the published recipe must not move: manifests already carry it"
        );
        assert_eq!(
            crate::workspace_overlay::fingerprint_overlay_documents(&documents, rel_path),
            PUBLISHED,
            "the overlay's document recipe must reproduce the published fingerprint"
        );
        assert_eq!(
            crate::workspace_overlay::fingerprint_content(content, rel_path),
            PUBLISHED,
            "the from-disk recipe must reproduce the published fingerprint"
        );
    }

    /// The behaviour the byte-level pin above exists for: a working tree that
    /// *is* the published snapshot must report nothing local at all.
    ///
    /// The manifest is produced by the publisher's own pipeline — index the
    /// directory, load the documents, group them by file — instead of by
    /// calling the working-tree recipe and comparing it with itself. That is
    /// what makes this able to fail: with the two recipes apart, an untouched
    /// checkout reports every one of its files as a local change.
    #[test]
    fn a_working_tree_equal_to_the_snapshot_has_no_overlay() {
        let workspace_dir = stdx::test_temp::tempdir().unwrap();
        let publisher_dir = stdx::test_temp::tempdir().unwrap();
        let workspace = workspace_dir.path();
        let file = workspace.join("CommonModule.bsl");
        std::fs::write(&file, "Процедура Базовая() Экспорт\nКонецПроцедуры\n").unwrap();
        // Two methods on one physical line: their chunks share a line span, so
        // the publisher's sort puts them in a different order than the chunker
        // returns them. Ordinary code cannot show that — its line numbers rise
        // with position, and both orders coincide.
        std::fs::write(
            workspace.join("OneLine.bsl"),
            "Процедура Б() Экспорт КонецПроцедуры Процедура А() Экспорт КонецПроцедуры\n",
        )
        .unwrap();

        let mut publisher =
            crate::SearchEngine::fts_only(&publisher_dir.path().join("baseline.db")).unwrap();
        publisher.index_directory_fts(workspace).unwrap();
        let published = publisher.load_indexed_documents(Some("code")).unwrap();
        let groups = group_documents_by_file(&published);
        assert_eq!(groups.len(), 2, "the fixture publishes both files");

        let manifest = crate::WorkspaceBaselineManifest {
            snapshot_id: "snap-1".to_owned(),
            snapshot_fingerprint: Some("fp-1".to_owned()),
            files: groups
                .iter()
                .map(|group| crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: group.collection.clone(),
                    path: group.path.clone(),
                    file_fingerprint: group.file_fingerprint.clone(),
                    document_count: group.documents.len(),
                    file_object_id: file_object_id_for(&group.collection, &group.file_fingerprint),
                })
                .collect(),
        };

        // A fresh engine per measurement, primed explicitly. `stats` alone never
        // walks the tree — it is the read-only status path — so on its own it
        // reports "no local changes" for an edited file just as happily as for
        // an untouched one.
        let overlay_files = |db: &str| {
            let mut engine = crate::SearchEngine::fts_only(&publisher_dir.path().join(db)).unwrap();
            engine.set_workspace_root(workspace);
            engine.set_serves_external_baseline(true).unwrap();
            engine.store().save_baseline_manifest(&manifest).unwrap();
            engine.prime_workspace_overlay().unwrap();
            engine.workspace_overlay_stats().unwrap().unwrap().overlay_files
        };

        assert_eq!(overlay_files("clean.db"), 0, "an untouched checkout has no local changes");

        // Zero above means nothing on its own — an overlay that never scanned
        // reports the same. Editing the very file the manifest describes must
        // move it.
        std::fs::write(&file, "Процедура Базовая() Экспорт\n\tВозврат;\nКонецПроцедуры\n").unwrap();
        assert_eq!(overlay_files("edited.db"), 1, "an edited file is a local change");
    }

    #[test]
    fn file_object_id_is_stable_for_same_collection_and_fingerprint() {
        let id_a = file_object_id_for("code", "abc");
        let id_b = file_object_id_for("code", "abc");
        let id_c = file_object_id_for("platform", "abc");

        assert_eq!(id_a, id_b);
        assert_ne!(id_a, id_c);
    }

    fn indexed_document(
        collection: &str,
        path: &str,
        symbol_name: &str,
        line_start: u32,
        content_hash: &str,
        text: &str,
    ) -> IndexedDocument {
        IndexedDocument {
            collection: collection.to_owned(),
            root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
            path: path.to_owned(),
            symbol_name: symbol_name.to_owned(),
            kind: "procedure".to_owned(),
            line_start,
            line_end: line_start + 1,
            text: text.to_owned(),
            content_hash: content_hash.to_owned(),
            graph_context: None,
            source_span: None,
        }
    }

    fn visible_snapshot_file(collection: &str, path: &str) -> VisibleSnapshotFile {
        rooted_visible_snapshot_file(collection, CONFIGURATION_ROOT_ID, path)
    }

    fn rooted_visible_snapshot_file(
        collection: &str,
        root_id: &str,
        path: &str,
    ) -> VisibleSnapshotFile {
        VisibleSnapshotFile {
            collection: collection.to_owned(),
            root_id: root_id.to_owned(),
            path: path.to_owned(),
            file_fingerprint: format!("fp:{collection}:{root_id}:{path}"),
            document_count: 1,
            file_object_id: format!("fo:{collection}:{root_id}:{path}"),
        }
    }

    /// Raises the pre-root shape of the schema with raw SQL.
    ///
    /// It cannot be built from the node's own steps: after this node the only producer of DDL
    /// always emits the root column, so a legacy schema has to be written by hand or the
    /// migration is never observed doing anything.
    fn raise_pre_root_schema(adapter: &PostgresBaselineAdapter, schema: &str) {
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "CREATE SCHEMA IF NOT EXISTS {schema};
                 CREATE TABLE {schema}._schema_metadata_ (
                     setting TEXT PRIMARY KEY,
                     value TEXT NOT NULL
                 );
                 INSERT INTO {schema}._schema_metadata_ VALUES ('schema_version', '1');
                 CREATE TABLE {schema}.snapshots (
                     id TEXT PRIMARY KEY,
                     corpus TEXT NOT NULL,
                     fingerprint TEXT NULL,
                     parent_snapshot_id TEXT NULL,
                     branch TEXT NULL,
                     commit_sha TEXT NULL,
                     created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
                 );
                 CREATE TABLE {schema}.file_objects (
                     id TEXT PRIMARY KEY,
                     collection TEXT NOT NULL,
                     file_fingerprint TEXT NOT NULL,
                     document_count INTEGER NOT NULL
                 );
                 CREATE TABLE {schema}.snapshot_files (
                     snapshot_id TEXT NOT NULL REFERENCES {schema}.snapshots(id) ON DELETE CASCADE,
                     collection TEXT NOT NULL,
                     path TEXT NOT NULL,
                     file_fingerprint TEXT NOT NULL,
                     document_count INTEGER NOT NULL,
                     file_object_id TEXT NOT NULL REFERENCES {schema}.file_objects(id),
                     PRIMARY KEY (snapshot_id, collection, path)
                 );
                 CREATE TABLE {schema}.snapshot_deletions (
                     snapshot_id TEXT NOT NULL REFERENCES {schema}.snapshots(id) ON DELETE CASCADE,
                     collection TEXT NOT NULL,
                     path TEXT NOT NULL,
                     PRIMARY KEY (snapshot_id, collection, path)
                 );
                 CREATE TABLE {schema}.serving_lexical (
                     snapshot_id TEXT NOT NULL REFERENCES {schema}.snapshots(id) ON DELETE CASCADE,
                     collection TEXT NOT NULL,
                     path TEXT NOT NULL,
                     ordinal INTEGER NOT NULL,
                     symbol_name TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     line_start INTEGER NOT NULL,
                     line_end INTEGER NOT NULL,
                     text TEXT NOT NULL,
                     tsv TSVECTOR NOT NULL,
                     PRIMARY KEY (snapshot_id, collection, path, ordinal)
                 );
                 CREATE INDEX idx_{schema}_snapshot_files_snapshot_path
                     ON {schema}.snapshot_files (snapshot_id, collection, path);
                 CREATE INDEX idx_{schema}_snapshot_deletions_snapshot_path
                     ON {schema}.snapshot_deletions (snapshot_id, collection, path);
                 CREATE TABLE {schema}.content_objects (
                     content_hash TEXT PRIMARY KEY,
                     text TEXT NOT NULL
                 );
                 CREATE TABLE {schema}.semantic_embeddings (
                     embedding_key TEXT NOT NULL,
                     model_id TEXT NOT NULL,
                     dimension INTEGER NOT NULL,
                     embedding BYTEA NOT NULL,
                     PRIMARY KEY (embedding_key, model_id, dimension)
                 );
                 CREATE TABLE {schema}.file_object_items (
                     file_object_id TEXT NOT NULL
                         REFERENCES {schema}.file_objects(id) ON DELETE CASCADE,
                     ordinal INTEGER NOT NULL,
                     symbol_name TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     line_start INTEGER NOT NULL,
                     line_end INTEGER NOT NULL,
                     content_hash TEXT NOT NULL
                         REFERENCES {schema}.content_objects(content_hash) ON DELETE RESTRICT,
                     PRIMARY KEY (file_object_id, ordinal)
                 );
                 CREATE TABLE {schema}.snapshot_heads (
                     corpus TEXT NOT NULL,
                     branch TEXT NOT NULL,
                     snapshot_id TEXT NOT NULL
                         REFERENCES {schema}.snapshots(id) ON DELETE CASCADE,
                     updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                     PRIMARY KEY (corpus, branch)
                 );"
            ))
            .unwrap();
    }

    fn primary_key_columns(adapter: &PostgresBaselineAdapter, table: &str) -> Vec<String> {
        let mut client = adapter.connect().unwrap();
        client
            .query_one(
                "SELECT array_agg(a.attname::text ORDER BY k.ord)
                   FROM pg_constraint c
                   CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum
                  WHERE c.conrelid = to_regclass($1) AND c.contype = 'p'",
                &[&table],
            )
            .unwrap()
            .get::<_, Option<Vec<String>>>(0)
            .unwrap_or_default()
    }

    fn index_columns(adapter: &PostgresBaselineAdapter, index: &str) -> Vec<String> {
        let mut client = adapter.connect().unwrap();
        client
            .query_one(
                "SELECT array_agg(a.attname::text ORDER BY k.ord)
                   FROM pg_index i
                   CROSS JOIN LATERAL unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord)
                   JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                  WHERE i.indexrelid = to_regclass($1)",
                &[&index],
            )
            .unwrap()
            .get::<_, Option<Vec<String>>>(0)
            .unwrap_or_default()
    }

    fn relation_exists(adapter: &PostgresBaselineAdapter, relation: &str) -> bool {
        let mut client = adapter.connect().unwrap();
        client.query_one("SELECT to_regclass($1) IS NOT NULL", &[&relation]).unwrap().get(0)
    }

    fn relation_oid(adapter: &PostgresBaselineAdapter, relation: &str) -> u32 {
        let mut client = adapter.connect().unwrap();
        client
            .query_one("SELECT to_regclass($1)::oid::int8", &[&relation])
            .unwrap()
            .get::<_, i64>(0) as u32
    }

    fn constraint_oid(adapter: &PostgresBaselineAdapter, table: &str) -> u32 {
        let mut client = adapter.connect().unwrap();
        client
            .query_one(
                "SELECT c.oid::int8 FROM pg_constraint c
                  WHERE c.conrelid = to_regclass($1) AND c.contype = 'p'",
                &[&table],
            )
            .unwrap()
            .get::<_, i64>(0) as u32
    }

    /// A throwaway schema name short enough that the generated index names still fit an
    /// identifier: PostgreSQL truncates at 63 bytes, and the longest generated name adds 37 to
    /// whatever is written here.
    fn unique_schema(prefix: &str) -> String {
        let nanos =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
                as u64;
        format!("bsl_{prefix}_{:02x}{:08x}", std::process::id() % 256, nanos as u32)
    }

    #[test]
    #[ignore = "requires an isolated live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn token_layout_claim_provenance_is_atomic_and_fails_closed() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to an isolated live Postgres");
        let layout = crate::token_policy::SEGMENTATION_VERSION;
        let claim = "profile-v1:runtime-fixture";

        let schema = unique_schema("tokenlayout");
        let legacy_schema = unique_schema("tokenlegacy");
        let legacy = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url.clone()).with_schema(&legacy_schema),
        )
        .unwrap();
        let _legacy_guard =
            TestSchemaGuard { adapter: legacy.clone(), schema: legacy_schema.clone() };
        legacy.migrate_storage().unwrap();
        legacy
            .publish_snapshot(
                &Snapshot::new("legacy", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &[indexed_document("code", "src/Legacy.bsl", "Legacy", 1, "legacy-hash", "body")],
            )
            .unwrap();
        let legacy_claimed = legacy.clone().with_token_layout_claim(layout, claim).unwrap();
        let legacy_error = legacy_claimed.ensure_token_layout_claim(layout, claim).unwrap_err();
        assert!(legacy_error.to_string().contains("token_layout_claim_required"));
        assert_eq!(legacy.list_snapshots(None, None, None, 10).unwrap().len(), 1);
        let mut legacy_client = legacy.connect().unwrap();
        let legacy_row = legacy_client
            .query_one(
                &format!(
                    "SELECT (SELECT COUNT(*) FROM {legacy_schema}.snapshots),
                            (SELECT COUNT(*) FROM {legacy_schema}.file_objects),
                            (SELECT COUNT(*) FROM {legacy_schema}.file_object_items)"
                ),
                &[],
            )
            .unwrap();
        let legacy_rows: (i64, i64, i64) =
            (legacy_row.get(0), legacy_row.get(1), legacy_row.get(2));
        assert_eq!(legacy_rows, (1, 1, 1), "legacy rows survive claim refusal");
        let claim_rows: i64 = legacy_client
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {legacy_schema}._schema_metadata_
                     WHERE setting IN ('token_layout_version', 'token_layout_claim')"
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(claim_rows, 0, "legacy refusal must not write a partial claim");
        assert!(!legacy
            .storage_table_exists(&mut *legacy_client, TOKEN_LAYOUT_PARTS_TABLE)
            .unwrap());

        let base = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _guard = TestSchemaGuard { adapter: base.clone(), schema: schema.clone() };
        base.migrate_storage().unwrap();
        let adapter = base.clone().with_token_layout_claim(layout, claim).unwrap();
        adapter.ensure_token_layout_claim(layout, claim).unwrap();

        let parts = || {
            let mut first =
                indexed_document("code", "src/A.bsl", "A (часть 1)", 1, "part-1", "abc");
            first.source_span = Some(SourceSpan {
                parent_symbol: "A".to_owned(),
                byte_start: 0,
                byte_end: 3,
                parent_byte_start: 0,
                parent_byte_end: 6,
                part_index: 1,
                part_count: 2,
            });
            let mut second =
                indexed_document("code", "src/A.bsl", "A (часть 2)", 2, "part-2", "def");
            second.source_span = Some(SourceSpan {
                parent_symbol: "A".to_owned(),
                byte_start: 3,
                byte_end: 6,
                parent_byte_start: 0,
                parent_byte_end: 6,
                part_index: 2,
                part_count: 2,
            });
            [first, second]
        };

        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "CREATE FUNCTION {schema}.reject_lexical_insert() RETURNS trigger
                   LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected lexical failure'; END $$;
                 CREATE TRIGGER reject_lexical_insert BEFORE INSERT ON {schema}.serving_lexical
                   FOR EACH ROW EXECUTE FUNCTION {schema}.reject_lexical_insert();"
            ))
            .unwrap();
        assert!(adapter
            .publish_snapshot(
                &Snapshot::new("partial", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &parts(),
            )
            .is_err());
        client
            .batch_execute(&format!(
                "DROP TRIGGER reject_lexical_insert ON {schema}.serving_lexical;
                 DROP FUNCTION {schema}.reject_lexical_insert();"
            ))
            .unwrap();
        for table in ["snapshots", "file_objects", "file_object_items", TOKEN_LAYOUT_PARTS_TABLE] {
            let count: i64 = client
                .query_one(&format!("SELECT COUNT(*) FROM {schema}.{table}"), &[])
                .unwrap()
                .get(0);
            assert_eq!(count, 0, "failed publish must roll back {table}");
        }
        assert!(adapter.snapshot_details("partial").unwrap().is_none());
        let marker_count: i64 = client
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {schema}._schema_metadata_
                     WHERE setting LIKE 'semantic_publication_complete:%'"
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(marker_count, 0, "a partial snapshot cannot become semantically complete");

        adapter
            .publish_snapshot(
                &Snapshot::new("complete", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &parts(),
            )
            .unwrap();
        let loaded = adapter
            .load_snapshot_documents(&Snapshot::new("complete", CorpusId::WorkspaceCode))
            .unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].source_span.as_ref().unwrap().parent_symbol, "A");
        assert_eq!(loaded[0].source_span.as_ref().unwrap().part_index, 1);
        assert_eq!(loaded[1].source_span.as_ref().unwrap().part_index, 2);
        assert!(adapter
            .snapshot_details("complete")
            .unwrap()
            .unwrap()
            .semantic_publication
            .is_none());

        let mut counts = || -> (i64, i64, i64, i64) {
            let row = client
                .query_one(
                    &format!(
                        "SELECT (SELECT COUNT(*) FROM {schema}.snapshots),
                                (SELECT COUNT(*) FROM {schema}.file_objects),
                                (SELECT COUNT(*) FROM {schema}.file_object_items),
                                (SELECT COUNT(*) FROM {schema}.file_object_parts)"
                    ),
                    &[],
                )
                .unwrap();
            (row.get(0), row.get(1), row.get(2), row.get(3))
        };
        let before = counts();
        let unconfigured =
            base.load_snapshot_documents(&Snapshot::new("complete", CorpusId::WorkspaceCode));
        assert!(unconfigured.is_err());
        let mismatched = base
            .with_token_layout_claim(layout, "profile-v1:other")
            .unwrap()
            .load_snapshot_documents(&Snapshot::new("complete", CorpusId::WorkspaceCode));
        assert!(mismatched.is_err());
        let after = counts();
        assert_eq!(before, after, "foreign and mismatched claims must preserve published rows");
    }

    /// Only code documents carry a source span. A claimed schema also stores documents of
    /// other collections (the reference corpus), and reading them back must not demand
    /// provenance rows the publication never had to write.
    #[test]
    #[ignore = "requires an isolated live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn token_layout_claim_reads_back_documents_without_source_spans() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to an isolated live Postgres");
        let layout = crate::token_policy::SEGMENTATION_VERSION;
        let claim = "profile-v1:reference-fixture";
        let schema = unique_schema("tokenref");
        let base = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _guard = TestSchemaGuard { adapter: base.clone(), schema: schema.clone() };
        base.migrate_storage().unwrap();
        let adapter = base.with_token_layout_claim(layout, claim).unwrap();
        adapter.ensure_token_layout_claim(layout, claim).unwrap();

        let platform = indexed_document("platform", "docs/A.md", "A", 1, "platform-a", "body");
        let mut code = indexed_document("code", "src/A.bsl", "A", 1, "code-a", "abc");
        code.source_span = Some(SourceSpan {
            parent_symbol: "A".to_owned(),
            byte_start: 0,
            byte_end: 3,
            parent_byte_start: 0,
            parent_byte_end: 3,
            part_index: 1,
            part_count: 1,
        });
        let snapshot = Snapshot::new("mixed", CorpusId::Reference);
        adapter
            .publish_snapshot(
                &snapshot,
                &SnapshotPublishMetadata::default(),
                &[platform.clone(), code.clone()],
            )
            .unwrap();

        let mut documents = adapter.load_snapshot_documents(&snapshot).unwrap();
        documents.sort_by(|left, right| left.collection.cmp(&right.collection));
        assert_eq!(documents, vec![code, platform]);
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn indexing_remote_publication_reader() {
        let url = std::env::var("BSL_TEST_PG_URL").expect("isolated Postgres URL required");
        let schema = unique_schema("indexing");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "INSERT INTO {schema}.snapshots (id, corpus, fingerprint)
             VALUES ('empty', 'code', 'fingerprint');"
            ))
            .unwrap();
        assert!(adapter.snapshot_details("absent").unwrap().is_none());
        let read = || adapter.snapshot_details("empty").unwrap().unwrap();
        assert!(read().semantic_publication.is_none());
        let set = |client: &mut postgres::Client, key: &str, value: &str| {
            client
                .execute(
                    &format!(
                        "INSERT INTO {schema}._schema_metadata_ (setting, value) VALUES ($1, $2)
                 ON CONFLICT (setting) DO UPDATE SET value = excluded.value"
                    ),
                    &[&key, &value],
                )
                .unwrap();
        };
        set(&mut client, "embedding_model", "model");
        set(&mut client, "embedding_dimension", "4");
        assert!(!read().semantic_publication.unwrap().complete);
        // Other identities/snapshots must not qualify this details row.
        for key in [
            "semantic_publication_complete:other:model:4",
            "semantic_publication_complete:empty:other:4",
            "semantic_publication_complete:empty:model:8",
        ] {
            set(&mut client, key, "complete");
            assert!(!read().semantic_publication.unwrap().complete);
        }
        let marker = "semantic_publication_complete:empty:model:4";
        set(&mut client, marker, "complete");
        let details = read();
        assert_eq!(details.snapshot.snapshot_id, "empty");
        assert_eq!(details.snapshot.fingerprint.as_deref(), Some("fingerprint"));
        assert_eq!((details.snapshot.files, details.snapshot.documents), (0, 0));
        let evidence = details.semantic_publication.unwrap();
        assert_eq!(
            (evidence.model_id.as_str(), evidence.dimension, evidence.complete),
            ("model", 4, true)
        );
        set(&mut client, marker, "invalidated");
        assert!(!read().semantic_publication.unwrap().complete);
        for dimension in ["bad", "0", "-1", "04", "184467440737095516160"] {
            set(&mut client, "embedding_dimension", dimension);
            assert!(read().semantic_publication.is_none(), "{dimension}");
        }
        set(&mut client, "embedding_dimension", "4");
        set(&mut client, "embedding_model", " ");
        assert!(read().semantic_publication.is_none());
    }

    /// The catalog after migration agrees with the generated SQL — for the keys AND for the two
    /// secondary indexes.
    ///
    /// The indexes are not padding. They are declared `CREATE INDEX IF NOT EXISTS` under a fixed
    /// name, so on a live database a re-declaration is skipped by name and the index keeps its
    /// old composition; nothing about the answers changes, only their cost, so that failure is
    /// invisible forever unless it is caught here.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_a_pre_root_schema_keys_every_carrier_and_index_by_root() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("preroot");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);

        assert_eq!(
            primary_key_columns(&adapter, &format!("{schema}.snapshot_files")),
            vec!["snapshot_id", "collection", "path"],
            "the fixture must start from the pre-root shape, or the migration is never observed"
        );

        adapter.migrate_storage().unwrap();

        // Из константы, и только обязательные: фикстура поднимает схему БЕЗ pgvector, поэтому
        // необязательного носителя в ней нет вовсе, а его миграция закрыта своим тестом.
        for (table, expected, _) in ROOTED_CARRIER_KEYS
            .iter()
            .filter(|(_, _, obligation)| *obligation == CarrierObligation::Required)
        {
            assert_eq!(
                primary_key_columns(&adapter, &format!("{schema}.{table}")),
                *expected,
                "{table} did not reach the rooted key"
            );
        }
        for table in ["snapshot_files", "snapshot_deletions"] {
            assert_eq!(
                index_columns(&adapter, &format!("{schema}.idx_{schema}_{table}_snapshot_path")),
                vec!["snapshot_id", "collection", "root_id", "path"],
                "the secondary index of {table} kept its pre-root composition"
            );
        }
    }

    /// An interrupted migration leaves the original key, not a half-migrated schema.
    ///
    /// What this actually gates is atomicity: applying the statements outside the transaction
    /// turns it red, because the earlier ones have already keyed the table by the time the last
    /// one fails. The version assertion below is a consistency check and NOT a second gate — an
    /// abort inside the statement loop never reaches the version write in any arrangement, so it
    /// would hold even if the stamp were moved back outside the transaction.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn an_interrupted_migration_leaves_the_original_key() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("interrupted");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);

        let mut statements = adapter.ensure_schema_statements();
        statements.push("SELECT 1 / 0".to_owned());
        let mut client = adapter.connect().unwrap();
        let error = adapter.migrate_structure(&mut client, &statements).unwrap_err();

        // Identified by SQLSTATE, not by message text: `SearchError::Postgres` renders as a bare
        // "db error" and keeps the server's own message in its source — where it arrives in the
        // server's language, so matching on English would pass or fail by locale.
        let code = std::error::Error::source(&error)
            .and_then(|source| source.downcast_ref::<postgres::Error>())
            .and_then(|pg| pg.code())
            .cloned();
        assert_eq!(
            code,
            Some(postgres::error::SqlState::DIVISION_BY_ZERO),
            "the interruption must surface, not be swallowed: {error}"
        );
        assert_eq!(
            primary_key_columns(&adapter, &format!("{schema}.snapshot_files")),
            vec!["snapshot_id", "collection", "path"],
            "a rolled-back migration must leave the original key"
        );
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(1),
            "a rolled-back migration must not claim the new version"
        );
    }

    /// A parent carrying one relative path under two roots, and a child deleting only the
    /// extension's copy. Written with raw SQL because the publisher does not carry roots yet.
    fn seed_two_rooted_files(adapter: &PostgresBaselineAdapter, schema: &str) {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "INSERT INTO {schema}.snapshots (id, corpus) VALUES ('parent', 'code');
                 INSERT INTO {schema}.snapshots (id, corpus, parent_snapshot_id)
                     VALUES ('child', 'code', 'parent');
                 INSERT INTO {schema}.file_objects VALUES
                     ('obj-cfg', 'code', 'fp-cfg', 2),
                     ('obj-ext', 'code', 'fp-ext', 1);
                 INSERT INTO {schema}.snapshot_files
                     (snapshot_id, collection, root_id, path,
                      file_fingerprint, document_count, file_object_id)
                     VALUES
                     ('parent', 'code', '', '{PATH}', 'fp-cfg', 2, 'obj-cfg'),
                     ('parent', 'code', 'Расш', '{PATH}', 'fp-ext', 1, 'obj-ext');
                 INSERT INTO {schema}.snapshot_deletions (snapshot_id, collection, root_id, path)
                     VALUES ('child', 'code', 'Расш', '{PATH}');"
            ))
            .unwrap();
    }

    /// Visibility distinguishes the roots THROUGH the adapter, not only in the pure fold.
    ///
    /// The fold is already gated offline, and it would stay green while the SQL projection fails
    /// to select the column or fills it wrongly — the central rule of this node broken in the
    /// plumbing, with every offline gate passing.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_deletion_shadows_only_its_own_root_through_the_adapter() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("visible");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        seed_two_rooted_files(&adapter, &schema);

        let mut client = adapter.connect().unwrap();
        let mut parent_roots: Vec<String> =
            materialize_visible_snapshot_files(&mut *client, &adapter, "parent")
                .unwrap()
                .into_iter()
                .map(|file| file.root_id)
                .collect();
        parent_roots.sort();
        let child_roots: Vec<String> =
            materialize_visible_snapshot_files(&mut *client, &adapter, "child")
                .unwrap()
                .into_iter()
                .map(|file| file.root_id)
                .collect();

        assert_eq!(
            parent_roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "one relative path under two roots is two files"
        );
        assert_eq!(
            child_roots,
            vec![CONFIGURATION_ROOT_ID.to_owned()],
            "deleting the extension's file must leave the configuration's alone"
        );
    }

    /// The server-side summaries count two roots as two files AND shadow a deletion by root.
    ///
    /// Two inputs, because each CTE has two independent branches. An implementation that added
    /// the root to the file branch and left the deletion branch rootless passes the first input
    /// — two live roots, two counted — and then shadows the wrong root on the second, which only
    /// an operator reading the summary would ever see.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn summaries_count_two_roots_and_shadow_the_deleted_one() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("summary");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        seed_two_rooted_files(&adapter, &schema);

        let parent = adapter.snapshot_details("parent").unwrap().unwrap();
        assert_eq!(parent.snapshot.files, 2, "two roots are two files");
        assert_eq!(parent.snapshot.documents, 3, "and their documents are counted apart");

        let child = adapter.snapshot_details("child").unwrap().unwrap();
        assert_eq!(child.snapshot.files, 1, "the deletion removes exactly one of the two");
        assert_eq!(
            child.snapshot.documents, 2,
            "the surviving file is the configuration's, so its two documents remain"
        );

        let listed = adapter.list_snapshots(None, None, None, 10).unwrap();
        let child_row = listed.iter().find(|record| record.snapshot_id == "child").unwrap();
        assert_eq!(
            (child_row.files, child_row.documents),
            (1, 2),
            "the batch totals must agree with the single-snapshot summary"
        );
    }

    /// The publisher writes two files where one relative path lives under two roots, and the
    /// content of the two is IDENTICAL.
    ///
    /// Identical content is not a detail of the stand. With different content the two files get
    /// different `file_object_id`s and the input stops being the one where a shared file object
    /// arises at all — and a shared file object is exactly what has to be shown not to fold two
    /// files into one row of `snapshot_files`.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn publishing_one_path_under_two_roots_writes_two_files_sharing_one_object() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("publish");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-один", "текст");
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        let snapshot = Snapshot::new("snap-roots".to_owned(), CorpusId::WorkspaceCode);

        let stats = adapter
            .publish_snapshot(
                &snapshot,
                &SnapshotPublishMetadata::default(),
                &[configuration, extension],
            )
            .expect("a rooted corpus is publishable now that the schema keys files by root");

        assert_eq!(stats.written_files, 2, "two roots are two files, not one merged row");

        let mut client = adapter.connect().unwrap();
        let rows = client
            .query(
                &format!(
                    "SELECT root_id, file_object_id FROM {schema}.snapshot_files
                      WHERE snapshot_id = 'snap-roots' ORDER BY root_id"
                ),
                &[],
            )
            .unwrap();
        let roots: Vec<String> = rows.iter().map(|row| row.get::<_, String>(0)).collect();
        let objects: Vec<String> = rows.iter().map(|row| row.get::<_, String>(1)).collect();
        assert_eq!(roots, vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()]);
        assert_eq!(
            objects[0], objects[1],
            "identical content legitimately shares one file object; identity lives in \
             snapshot_files, and it is the ROW that must be two"
        );

        let lexical_roots: Vec<String> = client
            .query(
                &format!(
                    "SELECT DISTINCT root_id FROM {schema}.serving_lexical
                      WHERE snapshot_id = 'snap-roots' ORDER BY root_id"
                ),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect();
        assert_eq!(
            lexical_roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "the lexical serving rows carry the root too, or search answers for the wrong file"
        );
    }

    /// What was published under a root comes back under that root, by both lexical routes.
    ///
    /// Reading is where the root stops being bookkeeping: a hit that names the configuration's
    /// file when the match is an extension's sends the caller to the wrong file on disk.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_published_root_comes_back_from_both_lexical_routes() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("read");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let configuration = indexed_document(
            "code",
            PATH,
            "Общий",
            1,
            "hash-один",
            "Процедура Общий КонецПроцедуры",
        );
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        let snapshot = Snapshot::new("snap-read".to_owned(), CorpusId::WorkspaceCode);
        adapter
            .publish_snapshot(
                &snapshot,
                &SnapshotPublishMetadata::default(),
                &[configuration, extension],
            )
            .unwrap();

        let mut documents_roots: Vec<String> = adapter
            .load_snapshot_documents(&snapshot)
            .unwrap()
            .into_iter()
            .map(|document| document.root_id)
            .collect();
        documents_roots.sort();
        documents_roots.dedup();
        assert_eq!(
            documents_roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "the corpus reader must return the identity the corpus was published under"
        );

        let mut hit_roots: Vec<String> = adapter
            .lexical_search_baseline("snap-read", "Общий", Some("code"), 10)
            .unwrap()
            .into_iter()
            .map(|hit| hit.root_id)
            .collect();
        hit_roots.sort();
        hit_roots.dedup();
        assert_eq!(
            hit_roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "a hit naming the wrong root sends the caller to the wrong file on disk"
        );
    }

    /// Inspection tells apart two files that share one file object.
    ///
    /// Sharing is legitimate — identical content under two roots — so the reference list is the
    /// only place an operator can see which file a row came from, and without the root the two
    /// rows are indistinguishable from a duplicate.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn inspection_tells_apart_two_files_sharing_one_object() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("inspect");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        seed_two_rooted_files(&adapter, &schema);
        {
            let mut client = adapter.connect().unwrap();
            client
                .batch_execute(&format!(
                    "UPDATE {schema}.snapshot_files SET file_object_id = 'obj-cfg'
                      WHERE snapshot_id = 'parent';"
                ))
                .unwrap();
        }

        let details = adapter.file_object_details("obj-cfg").unwrap().unwrap();
        let mut roots: Vec<String> =
            details.references.into_iter().map(|reference| reference.root_id).collect();
        roots.sort();

        assert_eq!(
            roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "two references to one object must say which file each of them is"
        );
    }

    /// The root travels the whole way: PostgreSQL manifest, local store, keys read back.
    ///
    /// Started at the production producer rather than at a manifest assembled in the test,
    /// because a circle that begins with a hand-built manifest cannot tell a correct producer
    /// from one that still stamps the configuration on every file.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_manifest_carries_the_root_to_the_local_store() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("manifest");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        seed_two_rooted_files(&adapter, &schema);

        let manifest = adapter.load_baseline_manifest("parent").unwrap();
        let dir = stdx::test_temp::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("bsl-search.db")).unwrap();
        store.save_baseline_manifest(&manifest).unwrap();

        let keys = store.load_baseline_manifest_fingerprints("code").unwrap().unwrap();
        let mut roots: Vec<String> = keys.keys().map(|key| key.root_id.clone()).collect();
        roots.sort();

        assert_eq!(
            roots,
            vec![CONFIGURATION_ROOT_ID.to_owned(), "Расш".to_owned()],
            "a manifest that flattens both files onto the configuration makes the consumer \
             compare an extension's file against the configuration's fingerprint"
        );
    }

    /// The collector does not mistake a live vector for an orphan on a rooted corpus.
    ///
    /// This is the other half of a connection that is invisible where either half is written:
    /// the collector rebuilds live keys from `sf.path` with NO root, which is correct only
    /// because the embedding key ignores the root. Whoever adds the root to the recipe breaks
    /// the collector in silence, and the price is deleting vectors that are in use — expensive
    /// to recompute and, until recomputed, semantic search answers nothing for those files.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_collector_keeps_the_vectors_of_a_rooted_corpus() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("gc");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        const TEXT: &str = "Процедура Общий() КонецПроцедуры";
        const OWN_PATH: &str = "CommonModules/ТолькоРасширение/Ext/Module.bsl";
        const OWN_TEXT: &str = "Процедура ТолькоРасширение() КонецПроцедуры";
        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-один", TEXT);
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        // A file living ONLY under a non-empty root. Without it this test cannot see the root
        // leaking into the key at all: the configuration's root is the empty string, so any
        // recipe that mixes it in leaves that file's key byte-for-byte unchanged, and a
        // fixture of shared files alone stays green for a collector that reads the root.
        let extension_only = IndexedDocument {
            root_id: "Расш".to_owned(),
            path: OWN_PATH.to_owned(),
            symbol_name: "ТолькоРасширение".to_owned(),
            content_hash: "hash-два".to_owned(),
            text: OWN_TEXT.to_owned(),
            ..configuration.clone()
        };
        adapter
            .publish_snapshot(
                &Snapshot::new("snap-gc".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &[configuration.clone(), extension, extension_only.clone()],
            )
            .unwrap();

        let live_key = crate::document::semantic_key_from_parts(
            PATH,
            &configuration.kind,
            &configuration.symbol_name,
            "",
            TEXT,
        );
        let extension_only_key = crate::document::semantic_key_from_parts(
            OWN_PATH,
            &extension_only.kind,
            &extension_only.symbol_name,
            "",
            OWN_TEXT,
        );
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (live_key.clone(), vec![0.1, 0.2, 0.3, 0.4]),
                    (extension_only_key.clone(), vec![0.5, 0.6, 0.7, 0.8]),
                ],
            )
            .unwrap();
        // Positive control: without a key that MUST be collected, this test is green for a
        // collector that deletes nothing at all.
        adapter
            .store_embeddings("model", 4, &[("ключ-сироты".to_owned(), vec![0.4, 0.3, 0.2, 0.1])])
            .unwrap();

        let report = adapter.garbage_collect(true).unwrap();

        assert_eq!(report.deleted_semantic_embeddings, 1, "exactly the orphan must go: {report:?}");
        let survivors: Vec<String> = adapter
            .connect()
            .unwrap()
            .query(
                &format!("SELECT embedding_key FROM {schema}.semantic_embeddings ORDER BY 1"),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect();
        let mut expected = vec![live_key, extension_only_key];
        expected.sort();
        assert_eq!(
            survivors, expected,
            "both vectors are live: one for a file published under two roots, one for a file \
             that exists only under the extension"
        );
    }

    /// A republish attempted DURING the final write is serialized behind it.
    ///
    /// `publish_snapshot` clears the snapshot's semantics as part of its own transaction, so the
    /// two operations must not interleave: rows computed from one version of the corpus, written
    /// after another version replaced it, would sit under a completeness mark that says they
    /// describe it.
    ///
    /// The rendezvous is a flag rather than a sleep: the republish waits until the write window
    /// is actually open, so the input hits the window on every run instead of when the timing
    /// happens to work out. Driven from another thread, because a synchronous republish would
    /// block on the lock our own transaction holds and the test would hang — which is what the
    /// first version of it did.
    ///
    /// The observable is the END STATE. With the lock the republish lands after our commit and
    /// its own invalidation clears the rows; without it, the republish commits BEFORE our insert,
    /// so its invalidation clears nothing and our rows survive the corpus they described.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_republish_during_the_final_write_waits_for_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("race");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        // The races must still hold while the semantic HNSW index exists.
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-один", "текст");
        adapter
            .publish_snapshot(
                &Snapshot::new("race".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&configuration),
            )
            .unwrap();

        // Without a stored embedding the write phase produces no rows at all, and "no rows at
        // the end" would then hold for any implementation — the assertion below would be green
        // whether or not the republish slipped in.
        adapter
            .store_embeddings(
                "model",
                4,
                &[(
                    crate::document::semantic_key_from_parts(
                        PATH,
                        &configuration.kind,
                        &configuration.symbol_name,
                        "",
                        &configuration.text,
                    ),
                    vec![0.1, 0.2, 0.3, 0.4],
                )],
            )
            .unwrap();

        let window_open = Arc::new(AtomicBool::new(false));
        let republisher = PostgresBaselineAdapter::new(config).unwrap();
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        let handle = {
            let window_open = Arc::clone(&window_open);
            let configuration = configuration.clone();
            std::thread::spawn(move || {
                for _ in 0..500 {
                    if window_open.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                republisher
                    .publish_snapshot(
                        &Snapshot::new("race".to_owned(), CorpusId::WorkspaceCode),
                        &SnapshotPublishMetadata::default(),
                        &[configuration, extension],
                    )
                    .unwrap();
            })
        };

        let open_the_window = |event: crate::external_baseline::SemanticPublishProgress| {
            if matches!(
                event,
                crate::external_baseline::SemanticPublishProgress::PhaseStarted {
                    phase: crate::external_baseline::SemanticPublishPhase::WriteServingRows,
                    ..
                }
            ) {
                window_open.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(3000));
            }
        };
        adapter
            .populate_serving_semantic_with_progress("race", "model", 4, Some(&open_the_window))
            .expect("the semantic write commits before the republish is allowed through");
        handle.join().unwrap();

        let rows: i64 = adapter
            .connect()
            .unwrap()
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {schema}.serving_semantic WHERE snapshot_id = 'race'"
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(
            rows, 0,
            "the republish must be ordered after the write, so its invalidation clears what the \
             write produced; rows surviving mean it slipped in between the check and the insert"
        );
    }

    /// A republish that COMMITS between planning and the final write is refused, not served.
    ///
    /// The lock taken before the write orders republishes that have not committed yet; one that
    /// already committed is simply invisible to it, and everything computed since — the file set,
    /// the strategy, the prepared rows — belongs to a corpus that no longer exists. Writing it
    /// under a completeness mark would claim the current snapshot is served by semantics of the
    /// previous one.
    ///
    /// The corpus here gains a ROOT rather than changing bytes, which is the case a byte-level
    /// notion of staleness misses entirely: the file's content is untouched and its identity is
    /// new. The republish runs synchronously from the `Plan` callback, which fires after the
    /// planning transaction has committed, so it cannot deadlock against a lock we still hold.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_snapshot_republished_between_planning_and_the_write_is_refused() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("restale");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        // The races must still hold while the semantic HNSW index exists.
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-cfg", "текст");
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        adapter
            .store_embeddings(
                "model",
                4,
                &[(
                    crate::document::semantic_key_from_parts(
                        PATH,
                        &configuration.kind,
                        &configuration.symbol_name,
                        "",
                        &configuration.text,
                    ),
                    vec![0.1, 0.2, 0.3, 0.4],
                )],
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("mid".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&configuration),
            )
            .unwrap();

        let republisher = PostgresBaselineAdapter::new(config).unwrap();
        let republish_once = std::cell::Cell::new(true);
        let republish = |event: crate::external_baseline::SemanticPublishProgress| {
            if matches!(event, crate::external_baseline::SemanticPublishProgress::Plan { .. })
                && republish_once.replace(false)
            {
                republisher
                    .publish_snapshot(
                        &Snapshot::new("mid".to_owned(), CorpusId::WorkspaceCode),
                        &SnapshotPublishMetadata::default(),
                        &[configuration.clone(), extension.clone()],
                    )
                    .unwrap();
            }
        };

        let error = adapter
            .populate_serving_semantic_with_progress("mid", "model", 4, Some(&republish))
            .expect_err(
                "a plan built for a corpus that has since been replaced must not be served",
            );
        assert_eq!(
            error.reason_code(),
            Some("snapshot_republished_while_publishing"),
            "the refusal must be the named one: {error}"
        );

        let mut client = adapter.connect().unwrap();
        let rows: i64 = client
            .query_one(
                &format!(
                    "SELECT COUNT(*) FROM {schema}.serving_semantic WHERE snapshot_id = 'mid'"
                ),
                &[],
            )
            .unwrap()
            .get(0);
        assert_eq!(rows, 0, "the refusal must roll back with its transaction");
        assert!(
            !semantic_publication_complete(&mut *client, &adapter, "mid", "model", 4).unwrap(),
            "and it must leave no completeness mark behind"
        );
    }

    /// A plan read from a snapshot that is already GONE is refused, not silently served.
    ///
    /// The parent's completeness mark lives in the metadata table, which no foreign key ties to
    /// `snapshots`, so it outlives the parent row. Planning then picks the incremental strategy
    /// on the strength of a mark whose snapshot is not there, the copy brings nothing, and the
    /// child would be marked complete over a corpus it never read. Two identical absences compare
    /// equal, which is why absence on either side counts as movement rather than as a match.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_plan_read_from_a_vanished_parent_is_refused() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("gone");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        // The races must still hold while the semantic HNSW index exists.
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        let parent_file = indexed_document("code", "src/A.bsl", "А", 1, "hash-а", "текст-а");
        let child_file = indexed_document("code", "src/B.bsl", "Б", 1, "hash-б", "текст-б");
        let key_of = |document: &IndexedDocument| {
            crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                "",
                &document.text,
            )
        };
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (key_of(&parent_file), vec![1.0, 0.0, 0.0, 0.0]),
                    (key_of(&child_file), vec![0.0, 1.0, 0.0, 0.0]),
                ],
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&parent_file),
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("child".to_owned(), CorpusId::WorkspaceCode).with_parent("parent"),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&child_file),
            )
            .unwrap();
        adapter.populate_serving_semantic("parent", "model", 4).unwrap();
        // The parent link forbids deleting the parent of a live child, so this state is
        // reachable only with the key taken off: a guard against damage, not a scenario.
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshots DROP CONSTRAINT snapshots_parent_fk;
                 DELETE FROM {schema}.snapshots WHERE id = 'parent'"
            ))
            .unwrap();

        let error = adapter
            .populate_serving_semantic("child", "model", 4)
            .expect_err("a plan whose parent is gone must not be served");
        assert_eq!(
            error.reason_code(),
            Some("snapshot_republished_while_publishing"),
            "the refusal must be the named one: {error}"
        );
        let message = error.to_string();
        assert!(
            message.contains("was already gone"),
            "a snapshot that is not there must not be reported as republished, or the operator \
             hunts the catalogue for a publication that never happened: {message}"
        );
        // The refusal is the one text this node shows an operator, and a line continuation that
        // loses its backslash pulls the indentation into the sentence. Neither rustfmt nor clippy
        // reads string contents, so the only thing that can notice is this.
        assert!(
            !message.contains("  "),
            "the message carries the source's indentation into the text: {message}"
        );

        let mut client = adapter.connect().unwrap();
        assert!(
            !semantic_publication_complete(&mut *client, &adapter, "child", "model", 4).unwrap(),
            "and it must leave no completeness mark behind"
        );
    }

    /// A PARENT republished between planning and the write is refused just as the snapshot is.
    ///
    /// The worse half of the same class, and the one a check on our own row alone misses: the
    /// parent's republish clears ITS rows and its completeness mark and never touches ours, so
    /// the copy-forward silently brings nothing, our own rows go in, and the gap is sealed under
    /// our completeness mark with nothing left to correct it later. Our own row's version does
    /// not move at all, which is exactly why the check answers for every snapshot the plan was
    /// read from rather than for the one being published.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_parent_republished_between_planning_and_the_write_is_refused() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("parstale");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        // The races must still hold while the semantic HNSW index exists.
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-cfg", "текст");
        let child_file = indexed_document("code", "src/B.bsl", "Б", 1, "hash-б", "текст-б");
        let key_of = |document: &IndexedDocument| {
            crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                "",
                &document.text,
            )
        };
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (key_of(&configuration), vec![1.0, 0.0, 0.0, 0.0]),
                    (key_of(&child_file), vec![0.0, 1.0, 0.0, 0.0]),
                ],
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&configuration),
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("child".to_owned(), CorpusId::WorkspaceCode).with_parent("parent"),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&child_file),
            )
            .unwrap();
        // Only a parent with a completeness mark makes the plan incremental, and only an
        // incremental plan reads the parent at all.
        adapter.populate_serving_semantic("parent", "model", 4).unwrap();

        let republisher = PostgresBaselineAdapter::new(config).unwrap();
        let republish_once = std::cell::Cell::new(true);
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        let republish_parent = |event: crate::external_baseline::SemanticPublishProgress| {
            if matches!(event, crate::external_baseline::SemanticPublishProgress::Plan { .. })
                && republish_once.replace(false)
            {
                republisher
                    .publish_snapshot(
                        &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                        &SnapshotPublishMetadata::default(),
                        &[configuration.clone(), extension.clone()],
                    )
                    .unwrap();
            }
        };

        let error = adapter
            .populate_serving_semantic_with_progress("child", "model", 4, Some(&republish_parent))
            .expect_err("a plan that copies from a parent replaced since must not be served");
        assert_eq!(
            error.reason_code(),
            Some("snapshot_republished_while_publishing"),
            "the refusal must be the named one: {error}"
        );
        assert!(
            error.to_string().contains("'parent'"),
            "and it must name the snapshot that moved, not the one being published: {error}"
        );

        let mut client = adapter.connect().unwrap();
        assert!(
            !semantic_publication_complete(&mut *client, &adapter, "child", "model", 4).unwrap(),
            "an incomplete corpus must not be left wearing a completeness mark"
        );
    }

    /// The PARENT the plan copies from is serialized behind the final write too.
    ///
    /// An incremental publish READS the parent's serving rows while writing its own, so a lock on
    /// the snapshot's own row is narrower than what the transaction touches: republishing the
    /// parent clears those rows without ever touching the child's row, and the copy takes a
    /// mixture of before and after.
    ///
    /// The parent's semantics are published FIRST on purpose. Without a completeness mark on the
    /// parent the strategy is `FullRebuild`, which reads nothing from the parent — the copy never
    /// happens, there is nothing to order, and the assertion below would fail against a correct
    /// implementation rather than a defective one.
    ///
    /// Observed by ORDER here, unlike its sibling. A republish of the snapshot ITSELF clears the
    /// snapshot's semantic rows, so there the end state tells the two designs apart. A republish
    /// of a PARENT clears only the parent's own rows — nothing invalidates a descendant — so the
    /// end state is identical either way and only the ordering differs.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_parent_republished_during_the_final_write_waits_for_it() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("ancest");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        // The races must still hold while the semantic HNSW index exists.
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let configuration = indexed_document("code", PATH, "Общий", 1, "hash-один", "текст");
        let child_file = indexed_document("code", "src/B.bsl", "Б", 1, "hash-б", "текст-б");
        adapter
            .publish_snapshot(
                &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&configuration),
            )
            .unwrap();
        adapter
            .publish_snapshot(
                &Snapshot::new("child".to_owned(), CorpusId::WorkspaceCode).with_parent("parent"),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&child_file),
            )
            .unwrap();
        // Without a stored embedding the write phase produces no rows, and the assertion below
        // would hold for any implementation.
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (
                        crate::document::semantic_key_from_parts(
                            "src/B.bsl",
                            &child_file.kind,
                            &child_file.symbol_name,
                            "",
                            &child_file.text,
                        ),
                        vec![0.1, 0.2, 0.3, 0.4],
                    ),
                    (
                        crate::document::semantic_key_from_parts(
                            PATH,
                            &configuration.kind,
                            &configuration.symbol_name,
                            "",
                            &configuration.text,
                        ),
                        vec![0.5, 0.6, 0.7, 0.8],
                    ),
                ],
            )
            .unwrap();
        // The completeness mark is what makes the child's plan incremental, and only an
        // incremental plan reads the parent at all.
        adapter
            .populate_serving_semantic_with_progress("parent", "model", 4, None)
            .expect("the parent's own semantics publish without a race");

        let window_open = Arc::new(AtomicBool::new(false));
        let write_finished = Arc::new(AtomicBool::new(false));
        let republish_waited = Arc::new(AtomicBool::new(false));
        let republisher = PostgresBaselineAdapter::new(config).unwrap();
        let extension = IndexedDocument { root_id: "Расш".to_owned(), ..configuration.clone() };
        let handle = {
            let window_open = Arc::clone(&window_open);
            let write_finished = Arc::clone(&write_finished);
            let waited = Arc::clone(&republish_waited);
            let configuration = configuration.clone();
            std::thread::spawn(move || {
                for _ in 0..500 {
                    if window_open.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                republisher
                    .publish_snapshot(
                        &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                        &SnapshotPublishMetadata::default(),
                        &[configuration, extension],
                    )
                    .unwrap();
                waited.store(write_finished.load(Ordering::SeqCst), Ordering::SeqCst);
            })
        };

        let open_the_window = |event: crate::external_baseline::SemanticPublishProgress| {
            if matches!(
                event,
                crate::external_baseline::SemanticPublishProgress::PhaseStarted {
                    phase: crate::external_baseline::SemanticPublishPhase::WriteServingRows,
                    ..
                }
            ) {
                window_open.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(3000));
            }
        };
        adapter
            .populate_serving_semantic_with_progress("child", "model", 4, Some(&open_the_window))
            .expect("the child's incremental publish copies the parent's rows and commits");
        write_finished.store(true, Ordering::SeqCst);
        handle.join().unwrap();

        let roots: Vec<String> = adapter
            .connect()
            .unwrap()
            .query(
                &format!(
                    "SELECT DISTINCT root_id FROM {schema}.snapshot_files
                      WHERE snapshot_id = 'parent' ORDER BY 1"
                ),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect();
        assert!(
            roots.iter().any(|root| root == "Расш"),
            "the republish must have happened, or this test proves nothing: {roots:?}"
        );
        assert!(
            republish_waited.load(Ordering::SeqCst),
            "the parent's republish committed while the semantic write was still running: the \
             lock is narrower than what the write reads, so the rows copied forward were a \
             mixture of the parent before and after"
        );
    }

    /// A pre-root `serving_semantic`, as a schema published before this node has it.
    fn raise_pre_root_serving_semantic(adapter: &PostgresBaselineAdapter, schema: &str) {
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "CREATE EXTENSION IF NOT EXISTS vector;
                 CREATE TABLE {schema}.serving_semantic (
                     snapshot_id TEXT NOT NULL REFERENCES {schema}.snapshots(id) ON DELETE CASCADE,
                     collection TEXT NOT NULL,
                     path TEXT NOT NULL,
                     ordinal INTEGER NOT NULL,
                     symbol_name TEXT NOT NULL,
                     kind TEXT NOT NULL,
                     line_start INTEGER NOT NULL,
                     line_end INTEGER NOT NULL,
                     model_id TEXT NOT NULL,
                     dimension INTEGER NOT NULL,
                     embedding vector NOT NULL,
                     PRIMARY KEY (snapshot_id, model_id, collection, path, ordinal)
                 );"
            ))
            .unwrap();
    }

    /// Migrating an EXISTING semantic carrier rebuilds its key and leaves its rows alone.
    ///
    /// The key is asserted here and nowhere else. A fresh database gets the right key from
    /// `CREATE TABLE`, and readiness only proves it can REFUSE a wrong key — neither says the
    /// migration fixed an already published schema. Without this, every gate in this file is
    /// green while an upgraded database carries version 3 over the old key and fails with a
    /// duplicate key on the first pair of files that share a path.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_an_existing_semantic_carrier_keys_it_by_root_and_keeps_its_rows() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("semkey");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);
        raise_pre_root_serving_semantic(&adapter, &schema);
        {
            let mut client = adapter.connect().unwrap();
            client
                .batch_execute(&format!(
                    "INSERT INTO {schema}.snapshots (id, corpus) VALUES ('snap-1', 'code');
                     INSERT INTO {schema}.serving_semantic VALUES
                         ('snap-1', 'code', 'src/A.bsl', 0, 'A', 'procedure', 0, 1,
                          'model', 4, '[1,0,0,0]');"
                ))
                .unwrap();
        }
        let row_version = |adapter: &PostgresBaselineAdapter| -> String {
            let mut client = adapter.connect().unwrap();
            client
                .query_one(&format!("SELECT xmin::text FROM {schema}.serving_semantic"), &[])
                .unwrap()
                .get(0)
        };
        let before = row_version(&adapter);

        adapter.migrate_storage().unwrap();

        assert_eq!(
            primary_key_columns(&adapter, &format!("{schema}.serving_semantic")),
            vec!["snapshot_id", "model_id", "collection", "root_id", "path", "ordinal"],
            "the migration must rebuild the key of a carrier that already existed"
        );
        let mut client = adapter.connect().unwrap();
        let (path, root_id): (String, String) = {
            let row = client
                .query_one(&format!("SELECT path, root_id FROM {schema}.serving_semantic"), &[])
                .unwrap();
            (row.get(0), row.get(1))
        };
        assert_eq!(path, "src/A.bsl", "the row must survive the migration");
        assert_eq!(root_id, CONFIGURATION_ROOT_ID, "a pre-root row belongs to the configuration");
        assert_eq!(before, row_version(&adapter), "the backfill rewrote the row");
        adapter.check_storage_readiness().expect("the migrated schema must be ready");
    }

    /// A schema WITHOUT the optional carrier migrates like any other.
    ///
    /// The backfill for `serving_semantic` runs inside the mandatory migration's transaction,
    /// where a plain `ALTER TABLE` on a missing table would roll the whole thing back and leave
    /// a database that never had the `vector` extension permanently unready. The table is dropped
    /// here rather than the extension removed, because the state that matters is the same one and
    /// this stand cannot be stripped of pgvector.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_a_schema_without_the_semantic_carrier_is_not_a_failure() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("nosem");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!("DROP TABLE {schema}.serving_semantic"))
            .unwrap();

        adapter
            .migrate_storage()
            .expect("a schema without the optional carrier must migrate, not roll back");

        adapter
            .check_storage_readiness()
            .expect("and it must be ready afterwards, optional carrier or not");
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT),
            "the version must be stamped, since the carrier that is missing is optional"
        );
    }

    /// Readiness answers about the optional carrier in THREE ways, not two.
    ///
    /// The third input is the one a two-way rule gets wrong: a table that exists with no primary
    /// key at all yields exactly the same NULL composition as a table that is not there. Reading
    /// that NULL as "absent" waves through a schema whose migration died between
    /// `DROP CONSTRAINT` and `ADD PRIMARY KEY` — the state readiness exists for.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn readiness_answers_three_ways_for_the_optional_carrier() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("optready");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        let forget_readiness = |adapter: &PostgresBaselineAdapter| {
            *adapter.storage_verified_at.lock().unwrap() = None;
        };

        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!("DROP TABLE {schema}.serving_semantic"))
            .unwrap();
        forget_readiness(&adapter);
        adapter
            .check_storage_readiness()
            .expect("an absent optional carrier is not a fault: pgvector may simply be missing");

        raise_pre_root_serving_semantic(&adapter, &schema);
        forget_readiness(&adapter);
        let error = adapter
            .check_storage_readiness()
            .expect_err("an optional carrier that EXISTS must carry the right key");
        assert!(
            error.to_string().contains("serving_semantic"),
            "the refusal must name the carrier: {error}"
        );

        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "ALTER TABLE {schema}.serving_semantic DROP CONSTRAINT serving_semantic_pkey"
            ))
            .unwrap();
        forget_readiness(&adapter);
        let error = adapter.check_storage_readiness().expect_err(
            "a carrier left with no key at all reads as NULL just like an absent one, and must \
             not be mistaken for it",
        );
        assert!(
            error.to_string().contains("serving_semantic"),
            "the refusal must name the carrier: {error}"
        );
    }

    /// A delta inherits the other root's semantics and rewrites only its own.
    ///
    /// Shadowing blind to the root would take the child's rooted file as covering the
    /// configuration's file of the same path, so the inherited row would never be copied.
    ///
    /// The parent's semantics are published first because only a parent with a completeness mark
    /// makes the plan incremental — without it the strategy rebuilds everything and copies
    /// nothing, and this test would pass without exercising the copy at all.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_delta_inherits_the_other_roots_semantics_and_rewrites_only_its_own() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("delta");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        let configuration =
            indexed_document("code", PATH, "Общий", 1, "hash-cfg", "текст-конфигурации");
        let mut extension =
            indexed_document("code", PATH, "Общий", 1, "hash-ext", "текст-расширения");
        extension.root_id = "Расш".to_owned();
        let mut extension_v2 =
            indexed_document("code", PATH, "Общий", 1, "hash-ext2", "текст-расширения-2");
        extension_v2.root_id = "Расш".to_owned();

        let key_of = |document: &IndexedDocument| {
            crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                "",
                &document.text,
            )
        };
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (key_of(&configuration), vec![1.0, 0.0, 0.0, 0.0]),
                    (key_of(&extension), vec![0.0, 1.0, 0.0, 0.0]),
                    (key_of(&extension_v2), vec![0.0, 0.0, 1.0, 0.0]),
                ],
            )
            .unwrap();

        adapter
            .publish_snapshot(
                &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &[configuration.clone(), extension],
            )
            .unwrap();
        adapter.populate_serving_semantic("parent", "model", 4).unwrap();

        adapter
            .publish_snapshot(
                &Snapshot::new("child".to_owned(), CorpusId::WorkspaceCode).with_parent("parent"),
                &SnapshotPublishMetadata::default(),
                &[configuration, extension_v2],
            )
            .unwrap();
        adapter.populate_serving_semantic("child", "model", 4).unwrap();

        let mut client = adapter.connect().unwrap();
        let rows: Vec<(String, String)> = client
            .query(
                &format!(
                    "SELECT root_id, embedding::text FROM {schema}.serving_semantic
                      WHERE snapshot_id = 'child' ORDER BY root_id"
                ),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();

        assert_eq!(
            rows,
            vec![
                (CONFIGURATION_ROOT_ID.to_owned(), "[1,0,0,0]".to_owned()),
                ("Расш".to_owned(), "[0,0,1,0]".to_owned()),
            ],
            "the configuration's row is inherited unchanged and only the extension's is rebuilt"
        );
    }

    /// Deleting a file under ONE root leaves the other root's semantics standing.
    ///
    /// The mirror of the inheritance case, and the one that loses data rather than merely missing
    /// it: shadowing by `(collection, path)` lets a deletion under the extension shadow the
    /// configuration's file of the same relative path, so the surviving file is served by nothing.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_deletion_under_one_root_leaves_the_other_roots_semantics_standing() {
        const PATH: &str = "CommonModules/Общий/Ext/Module.bsl";
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("delroot");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        let configuration =
            indexed_document("code", PATH, "Общий", 1, "hash-cfg", "текст-конфигурации");
        let mut extension =
            indexed_document("code", PATH, "Общий", 1, "hash-ext", "текст-расширения");
        extension.root_id = "Расш".to_owned();
        let key_of = |document: &IndexedDocument| {
            crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                "",
                &document.text,
            )
        };
        adapter
            .store_embeddings(
                "model",
                4,
                &[
                    (key_of(&configuration), vec![1.0, 0.0, 0.0, 0.0]),
                    (key_of(&extension), vec![0.0, 1.0, 0.0, 0.0]),
                ],
            )
            .unwrap();

        adapter
            .publish_snapshot(
                &Snapshot::new("parent".to_owned(), CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &[configuration.clone(), extension],
            )
            .unwrap();
        adapter.populate_serving_semantic("parent", "model", 4).unwrap();

        // The extension is gone from the tree, so publishing without it records a deletion for
        // its root alone.
        adapter
            .publish_snapshot(
                &Snapshot::new("child".to_owned(), CorpusId::WorkspaceCode).with_parent("parent"),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&configuration),
            )
            .unwrap();
        adapter.populate_serving_semantic("child", "model", 4).unwrap();

        let mut client = adapter.connect().unwrap();
        let rows: Vec<(String, String)> = client
            .query(
                &format!(
                    "SELECT root_id, embedding::text FROM {schema}.serving_semantic
                      WHERE snapshot_id = 'child' ORDER BY root_id"
                ),
                &[],
            )
            .unwrap()
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();

        assert_eq!(
            rows,
            vec![(CONFIGURATION_ROOT_ID.to_owned(), "[1,0,0,0]".to_owned())],
            "the deletion belongs to the extension's root and must not take the configuration \
             file with it"
        );
    }

    /// Every read the plan is built from sees ONE snapshot of the data.
    ///
    /// Observed as the value in force inside production's own transaction, not as a property of
    /// the source: a structural check ("the reads share the same `&mut Transaction`") is green
    /// for a READ COMMITTED transaction, where every statement takes a fresh snapshot and a
    /// concurrent republish can commit between the parent lookup and the file rows.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_planning_transaction_holds_one_snapshot_of_the_data() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("isolation");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        seed_two_rooted_files(&adapter, &schema);
        super::OBSERVED_PLANNING_ISOLATION.with(|cell| *cell.borrow_mut() = None);

        let _ = adapter.populate_serving_semantic_with_progress("parent", "model", 8, None);

        assert_eq!(
            super::OBSERVED_PLANNING_ISOLATION.with(|cell| cell.borrow().clone()),
            Some("repeatable read".to_owned()),
            "planning must run at REPEATABLE READ, or the reads it combines may disagree"
        );
    }

    /// A build that knows roots refuses a pre-root schema by name, and stops refusing once the
    /// schema is migrated.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_pre_root_schema_is_refused_by_name_until_it_is_migrated() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("version");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);

        let error = adapter.check_storage_readiness().unwrap_err();
        assert!(
            matches!(error, crate::SearchError::SchemaVersionMismatch { actual: Some(1), .. }),
            "a pre-root schema must be named, not met with a raw SQL error: {error}"
        );

        adapter.migrate_storage().unwrap();

        adapter.check_storage_readiness().expect("a migrated schema must be accepted");
    }

    /// Readiness refuses a carrier whose key lost the root, even though the column is still
    /// there and the table still has a key.
    ///
    /// That exact state is what makes this a control rather than a formality: an implementation
    /// checking "is the column present" and one checking "is there any key at all" both refuse a
    /// dropped column and a keyless table, so those inputs would be green for the very
    /// implementations this test exists to tell apart.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn readiness_refuses_a_carrier_whose_key_lost_the_root() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("keyless");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);
        adapter.migrate_storage().unwrap();

        {
            let mut client = adapter.connect().unwrap();
            client
                .batch_execute(&format!(
                    "ALTER TABLE {schema}.snapshot_files
                         DROP CONSTRAINT snapshot_files_pkey;
                     ALTER TABLE {schema}.snapshot_files
                         ADD PRIMARY KEY (snapshot_id, collection, path);"
                ))
                .unwrap();
        }
        assert!(
            primary_key_columns(&adapter, &format!("{schema}.snapshot_files"))
                .contains(&"snapshot_id".to_owned()),
            "the tampered table must still have a key, or weak implementations pass too"
        );

        // A fresh adapter: a successful check is cached for a minute, and the one above warmed it.
        let cold = PostgresBaselineAdapter::new(config).unwrap();
        let error = cold.check_storage_readiness().unwrap_err();

        assert!(
            error.to_string().contains("snapshot_files"),
            "the refusal must name the carrier that lost the root: {error}"
        );
        assert!(!error.is_retryable(), "a schema this build cannot serve is terminal: {error}");
    }

    /// A migrator refuses a schema newer than the one it knows, and leaves it untouched.
    ///
    /// Forward-only is a property of the migration, not of the operator's memory: running an
    /// older build's `admin migrate` against a migrated schema would otherwise stamp its own
    /// version back over the newer one and rebuild the keys to its own shape — undoing the
    /// version barrier that protects every other consumer.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_a_newer_schema_is_refused_and_changes_nothing() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("newer");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "UPDATE {schema}._schema_metadata_ SET value = '5' WHERE setting = 'schema_version'"
            ))
            .unwrap();

        let error = adapter.migrate_storage().unwrap_err();

        assert!(
            matches!(
                error,
                crate::SearchError::SchemaVersionMismatch { actual: Some(5), expected: 4, .. }
            ),
            "a newer schema must be named, not quietly downgraded: {error}"
        );
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(5),
            "the refusal must leave the newer version in place"
        );
    }

    /// A schema at version 3 is served by this build without a migration, and search stays exact.
    ///
    /// This is the rolling-upgrade half of the compatibility window: binaries are replaced before
    /// `admin migrate` stamps 4, so a version three schema must be readable by the code that also
    /// knows how to build the index.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_version_three_schema_is_ready_and_search_stays_exact() {
        let (adapter, _guard, schema) = live_adapter("vthree");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        embed_all(&adapter, &[&document]);
        publish_plain(
            &adapter,
            Snapshot::new("v3", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        adapter.populate_serving_semantic("v3", "model", 4).unwrap();
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "UPDATE {schema}._schema_metadata_ SET value = '3' WHERE setting = 'schema_version'"
            ))
            .unwrap();

        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let reader = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        reader.check_storage_readiness().expect("a version three schema is still served");

        let hits = reader
            .semantic_search_baseline("v3", &[1.0, 0.0, 0.5, 0.0], "model", 4, None, 10)
            .unwrap();
        assert_eq!(hits.len(), 1, "exact search must keep working on a version three schema");
        let ann = query_strings(
            &reader,
            &format!(
                "SELECT indexname FROM pg_indexes
                  WHERE schemaname = '{schema}' AND indexdef ILIKE '%USING hnsw%'"
            ),
        );
        assert!(ann.is_empty(), "no ANN index exists on a schema at version three: {ann:?}");

        reader.migrate_storage().expect("the migration brings three to four");
        assert_eq!(
            reader.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT)
        );
    }

    /// Readiness refuses a key that CONTAINS the root but is not the key the storage needs.
    ///
    /// The weaker rule — "root_id appears somewhere in the primary key" — accepts a key of
    /// `(root_id)`, which cannot tell two files apart at all. Its damage would then surface as a
    /// duplicate-key error in the middle of a publish, instead of as a named refusal before one.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn readiness_refuses_a_key_that_merely_contains_the_root() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("partialkey");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let adapter = PostgresBaselineAdapter::new(config.clone()).unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshot_files DROP CONSTRAINT snapshot_files_pkey;
                 ALTER TABLE {schema}.snapshot_files ADD PRIMARY KEY (root_id, path);"
            ))
            .unwrap();
        assert!(
            primary_key_columns(&adapter, &format!("{schema}.snapshot_files"))
                .contains(&"root_id".to_owned()),
            "the tampered key must still CONTAIN the root, or the weak rule refuses it too and \
             this control proves nothing"
        );

        let cold = PostgresBaselineAdapter::new(config).unwrap();
        let error = cold.check_storage_readiness().unwrap_err();

        assert!(
            error.to_string().contains("snapshot_files"),
            "the refusal must name the carrier: {error}"
        );
    }

    /// A schema name is refused exactly when two index names truly collide — and not before.
    ///
    /// Both directions are checked because the earlier guard was wrong in the tolerant one: it
    /// refused as soon as the longest name stopped fitting, which is well before any collision,
    /// and that refusal blocks migration outright for a deployment whose only sin is a longish
    /// schema name.
    #[test]
    fn a_schema_name_is_refused_only_when_index_names_actually_collide() {
        let refusal_for = |schema: &str| {
            PostgresBaselineAdapter::new(
                ExternalBaselineConfig::postgres("postgres://127.0.0.1:1").with_schema(schema),
            )
            .unwrap()
            .migrate_storage()
            .unwrap_err()
        };

        // Long enough that names are truncated, short enough that they stay distinct.
        let tolerated = refusal_for(&"a".repeat(30));
        assert_eq!(
            tolerated.reason_code(),
            Some("postgres_connect_failed"),
            "truncation alone is harmless — PostgreSQL cuts declaration and lookup alike: \
             {tolerated}"
        );

        // Long enough that two names become one after the cut.
        let refused = refusal_for(&"a".repeat(50));
        assert_eq!(
            refused.reason_code(),
            Some("schema_name_too_long"),
            "a real collision must be named before the database is touched: {refused}"
        );
    }

    /// The guard reads the index names out of the DDL, so one added later is covered without
    /// anyone remembering this list.
    #[test]
    fn the_guard_sees_every_index_the_ddl_declares() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        let names = adapter.generated_index_names();

        assert!(
            names.iter().any(|name| name.ends_with("_serving_semantic_snapshot_model")),
            "the optional half of the schema declares indexes too: {names:?}"
        );
        assert!(
            names.iter().any(|name| name.ends_with("_serving_semantic_hnsw")),
            "the managed ANN index must be under the collision guard as well: {names:?}"
        );
        assert!(
            names.len() >= 10,
            "the DDL declares more indexes than this; the scan is missing some: {names:?}"
        );
    }

    /// Re-running the migration is a genuine no-op, proved by object identity.
    ///
    /// Composition alone cannot prove it: an implementation that unconditionally drops and
    /// recreates already-correct keys shows the same final composition — while taking the heavy
    /// lock on the largest tables of the schema on every `admin migrate`.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_an_already_rooted_schema_rebuilds_nothing() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("noop");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);
        adapter.migrate_storage().unwrap();

        // Из константы, а не своим списком: носитель, добавленный туда, попадает под проверку
        // тем же действием, которым объявлен. `serving_semantic` здесь и самый дорогой —
        // повторная перестройка её ключа берёт ACCESS EXCLUSIVE на таблицу векторов.
        // Из константы, а не своим списком, но только по СУЩЕСТВУЮЩИМ таблицам: без pgvector
        // необязательного носителя в схеме нет, и спрашивать его oid значило бы превратить
        // состояние, которое миграция терпит намеренно, в панику каталога.
        let carriers: Vec<&str> = ROOTED_CARRIER_KEYS
            .iter()
            .map(|(table, _, _)| *table)
            .filter(|table| relation_exists(&adapter, &format!("{schema}.{table}")))
            .collect();
        let indexes = ["snapshot_files", "snapshot_deletions"];
        let keys_before: Vec<u32> = carriers
            .iter()
            .map(|table| constraint_oid(&adapter, &format!("{schema}.{table}")))
            .collect();
        let indexes_before: Vec<u32> = indexes
            .iter()
            .map(|table| {
                relation_oid(&adapter, &format!("{schema}.idx_{schema}_{table}_snapshot_path"))
            })
            .collect();

        adapter.migrate_storage().unwrap();

        let keys_after: Vec<u32> = carriers
            .iter()
            .map(|table| constraint_oid(&adapter, &format!("{schema}.{table}")))
            .collect();
        let indexes_after: Vec<u32> = indexes
            .iter()
            .map(|table| {
                relation_oid(&adapter, &format!("{schema}.idx_{schema}_{table}_snapshot_path"))
            })
            .collect();

        assert_eq!(keys_before, keys_after, "a primary key was rebuilt on an unchanged schema");
        assert_eq!(
            indexes_before, indexes_after,
            "a secondary index was rebuilt on an unchanged schema"
        );
    }

    /// Existing rows survive the migration without being rewritten.
    ///
    /// The third assertion is the one the invariant exists for: the first two are green for an
    /// implementation that ran `UPDATE … SET root_id = root_id` over every row, and on a corpus
    /// the size of ERP that is the difference between a cheap migration and a full rewrite.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migration_backfills_the_root_without_rewriting_a_row() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("backfill");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        raise_pre_root_schema(&adapter, &schema);
        {
            let mut client = adapter.connect().unwrap();
            client
                .batch_execute(&format!(
                    "INSERT INTO {schema}.snapshots (id, corpus) VALUES ('snap-1', 'code');
                     INSERT INTO {schema}.file_objects VALUES ('obj-1', 'code', 'fp-1', 1);
                     INSERT INTO {schema}.snapshot_files
                         VALUES ('snap-1', 'code', 'src/A.bsl', 'fp-1', 1, 'obj-1');"
                ))
                .unwrap();
        }
        let row_version = |adapter: &PostgresBaselineAdapter| -> String {
            let mut client = adapter.connect().unwrap();
            client
                .query_one(&format!("SELECT xmin::text FROM {schema}.snapshot_files"), &[])
                .unwrap()
                .get(0)
        };
        let before = row_version(&adapter);

        adapter.migrate_storage().unwrap();

        let mut client = adapter.connect().unwrap();
        let (path, root_id): (String, String) = {
            let row = client
                .query_one(&format!("SELECT path, root_id FROM {schema}.snapshot_files"), &[])
                .unwrap();
            (row.get(0), row.get(1))
        };
        assert_eq!(path, "src/A.bsl", "the row must survive the migration");
        assert_eq!(root_id, CONFIGURATION_ROOT_ID, "a pre-root row belongs to the configuration");
        assert_eq!(before, row_version(&adapter), "the migration rewrote the row");

        client
            .batch_execute(&format!("UPDATE {schema}.snapshot_files SET document_count = 2"))
            .unwrap();
        assert_ne!(
            before,
            row_version(&adapter),
            "positive control: a real rewrite must move the row version, or this gate is blind"
        );
    }

    /// Drops the throwaway test schema even when an assertion panics mid-test.
    struct TestSchemaGuard {
        adapter: PostgresBaselineAdapter,
        schema: String,
    }

    impl Drop for TestSchemaGuard {
        fn drop(&mut self) {
            if let Ok(mut client) = self.adapter.connect() {
                let _ =
                    client.batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
            }
        }
    }

    fn materialized_summary(
        adapter: &PostgresBaselineAdapter,
        snapshot_id: &str,
    ) -> EffectiveSnapshotSummary {
        let mut client = adapter.connect().unwrap();
        let visible = materialize_visible_snapshot_files(&mut *client, adapter, snapshot_id)
            .unwrap_or_else(|error| panic!("materialize {snapshot_id}: {error}"));
        let mut documents = 0usize;
        let mut by_collection = std::collections::BTreeMap::<String, (usize, usize)>::new();
        for file in &visible {
            documents += file.document_count;
            let entry = by_collection.entry(file.collection.clone()).or_default();
            entry.0 += 1;
            entry.1 += file.document_count;
        }
        let collections = by_collection
            .into_iter()
            .map(|(collection, (files, documents))| BaselineCollectionRecord {
                collection,
                files,
                documents,
            })
            .collect();
        EffectiveSnapshotSummary {
            total_files: visible.len(),
            total_documents: documents,
            collections,
        }
    }

    /// Parity oracle for the server-side summary aggregate: every snapshot's counts must
    /// equal a recount over the materialized visible-file map, which stays the semantic
    /// reference for resolve and publish paths.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn snapshot_summary_aggregate_matches_materialized_visibility_on_live_postgres() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("parity");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        let corpus = CorpusId::WorkspaceCode;
        let metadata = SnapshotPublishMetadata::default();
        let changed_a = [
            indexed_document("code", "src/A.bsl", "A1", 10, "hash-a1-v2", "text-a1-v2"),
            indexed_document("code", "src/A.bsl", "A2", 20, "hash-a2-v2", "text-a2-v2"),
            indexed_document("code", "src/A.bsl", "A3", 30, "hash-a3", "text-a3"),
        ];

        adapter
            .publish_snapshot(
                &Snapshot::new("snap-1", corpus.clone()),
                &metadata,
                &[
                    indexed_document("code", "src/A.bsl", "A1", 10, "hash-a1", "text-a1"),
                    indexed_document("code", "src/A.bsl", "A2", 20, "hash-a2", "text-a2"),
                    indexed_document("code", "src/B.bsl", "B", 10, "hash-b", "text-b"),
                    indexed_document("platform", "std/P.bsl", "P", 10, "hash-p", "text-p"),
                ],
            )
            .unwrap();
        // B and P are not republished: the publish path records them as deletions.
        adapter
            .publish_snapshot(
                &Snapshot::new("snap-2", corpus.clone()).with_parent("snap-1"),
                &metadata,
                &[
                    changed_a[0].clone(),
                    changed_a[1].clone(),
                    changed_a[2].clone(),
                    indexed_document("code", "src/C.bsl", "C", 10, "hash-c", "text-c"),
                ],
            )
            .unwrap();
        // A is byte-identical to snap-2, so it is reused (visible via the parent row only);
        // P returns after an ancestor deletion; C drops out.
        adapter
            .publish_snapshot(
                &Snapshot::new("snap-3", corpus.clone()).with_parent("snap-2"),
                &metadata,
                &[
                    changed_a[0].clone(),
                    changed_a[1].clone(),
                    changed_a[2].clone(),
                    indexed_document("code", "src/D.bsl", "D1", 10, "hash-d1", "text-d1"),
                    indexed_document("code", "src/D.bsl", "D2", 20, "hash-d2", "text-d2"),
                    indexed_document("platform", "std/P.bsl", "P", 10, "hash-p", "text-p"),
                ],
            )
            .unwrap();
        // An empty publish over a non-empty parent turns every visible file into a deletion.
        adapter
            .publish_snapshot(
                &Snapshot::new("snap-4", corpus.clone()).with_parent("snap-3"),
                &metadata,
                &[],
            )
            .unwrap();
        adapter
            .publish_snapshot(&Snapshot::new("root-empty", corpus.clone()), &metadata, &[])
            .unwrap();

        // A file row and a deletion row for the same key in the same snapshot cannot come
        // out of the publish path; the deletion must win on the ancestry-position tie.
        {
            let mut client = adapter.connect().unwrap();
            client
                .execute(
                    &format!(
                        "INSERT INTO {} (id, collection, file_fingerprint, document_count)
                         VALUES ($1, $2, $3, $4)",
                        adapter.table("file_objects")
                    ),
                    &[&"adversarial-fo", &"code", &"adversarial-fp", &7i32],
                )
                .unwrap();
            client
                .execute(
                    &format!(
                        "INSERT INTO {} (snapshot_id, collection, path, file_fingerprint,
                                         document_count, file_object_id)
                         VALUES ($1, $2, $3, $4, $5, $6)",
                        adapter.table("snapshot_files")
                    ),
                    &[
                        &"snap-3",
                        &"code",
                        &"src/Shadowed.bsl",
                        &"adversarial-fp",
                        &7i32,
                        &"adversarial-fo",
                    ],
                )
                .unwrap();
            client
                .execute(
                    &format!(
                        "INSERT INTO {} (snapshot_id, collection, path) VALUES ($1, $2, $3)",
                        adapter.table("snapshot_deletions")
                    ),
                    &[&"snap-3", &"code", &"src/Shadowed.bsl"],
                )
                .unwrap();
        }

        struct SnapshotExpectation {
            snapshot_id: &'static str,
            files: usize,
            documents: usize,
            collections: &'static [(&'static str, usize, usize)],
        }
        let expectations = [
            SnapshotExpectation {
                snapshot_id: "snap-1",
                files: 3,
                documents: 4,
                collections: &[("code", 2, 3), ("platform", 1, 1)],
            },
            SnapshotExpectation {
                snapshot_id: "snap-2",
                files: 2,
                documents: 4,
                collections: &[("code", 2, 4)],
            },
            SnapshotExpectation {
                snapshot_id: "snap-3",
                files: 3,
                documents: 6,
                collections: &[("code", 2, 5), ("platform", 1, 1)],
            },
            SnapshotExpectation { snapshot_id: "snap-4", files: 0, documents: 0, collections: &[] },
            SnapshotExpectation {
                snapshot_id: "root-empty",
                files: 0,
                documents: 0,
                collections: &[],
            },
        ];
        for expectation in &expectations {
            let snapshot_id = expectation.snapshot_id;
            let details = adapter
                .snapshot_details(snapshot_id)
                .unwrap()
                .unwrap_or_else(|| panic!("snapshot {snapshot_id} must exist"));
            let materialized = materialized_summary(&adapter, snapshot_id);
            assert_eq!(
                materialized.total_files, expectation.files,
                "{snapshot_id}: materialized files"
            );
            assert_eq!(
                materialized.total_documents, expectation.documents,
                "{snapshot_id}: materialized documents"
            );
            assert_eq!(
                details.snapshot.files, materialized.total_files,
                "{snapshot_id}: aggregate files diverge from materialization"
            );
            assert_eq!(
                details.snapshot.documents, materialized.total_documents,
                "{snapshot_id}: aggregate documents diverge from materialization"
            );
            assert_eq!(
                details.collections, materialized.collections,
                "{snapshot_id}: aggregate collections diverge from materialization"
            );
            let expected_collections: Vec<BaselineCollectionRecord> = expectation
                .collections
                .iter()
                .map(|(collection, files, documents)| BaselineCollectionRecord {
                    collection: (*collection).to_owned(),
                    files: *files,
                    documents: *documents,
                })
                .collect();
            assert_eq!(details.collections, expected_collections, "{snapshot_id}: collections");
        }

        let listed = adapter.list_snapshots(None, None, None, 10).unwrap();
        assert_eq!(listed.len(), expectations.len(), "listing must cover every snapshot");
        for record in &listed {
            let materialized = materialized_summary(&adapter, &record.snapshot_id);
            assert_eq!(
                record.files, materialized.total_files,
                "{}: listed files diverge from materialization",
                record.snapshot_id
            );
            assert_eq!(
                record.documents, materialized.total_documents,
                "{}: listed documents diverge from materialization",
                record.snapshot_id
            );
        }
    }

    /// The batched totals path reimplements ancestry walking in SQL; it must surface the same
    /// cycle / missing-parent errors as the iterative `snapshot_ancestry_ids`, and pick the error
    /// deterministically (first corrupt seed in listing order) when several seeds are corrupt.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn snapshot_totals_batch_surfaces_corrupt_ancestry_on_live_postgres() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("corrupt");
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        // A healthy snapshot, plus two corrupt ones inserted directly: the publish path cannot
        // produce a self-cycle or a parent pointing at a non-existent snapshot.
        adapter
            .publish_snapshot(
                &Snapshot::new("good", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                &[indexed_document("code", "src/A.bsl", "A", 5, "hash-a", "text-a")],
            )
            .unwrap();
        {
            let mut client = adapter.connect().unwrap();
            // A dangling parent is refused by the parent link; only damage done with the key
            // taken off produces one.
            client
                .batch_execute(&format!(
                    "ALTER TABLE {schema}.snapshots DROP CONSTRAINT snapshots_parent_fk"
                ))
                .unwrap();
            let insert = format!(
                "INSERT INTO {} (id, corpus, parent_snapshot_id) VALUES ($1, $2, $3)",
                adapter.table("snapshots")
            );
            client.execute(&insert, &[&"cyc", &"workspace-code", &"cyc"]).unwrap();
            client.execute(&insert, &[&"dang", &"workspace-code", &"ghost"]).unwrap();
        }

        let mut client = adapter.connect().unwrap();
        let seed = |ids: &[&str]| ids.iter().map(|id| (*id).to_owned()).collect::<Vec<String>>();

        let healthy =
            effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["good"])).unwrap();
        let reference = materialized_summary(&adapter, "good");
        assert_eq!(
            healthy.get("good").copied(),
            Some((reference.total_files, reference.total_documents)),
            "healthy seed totals must match the materialized reference",
        );

        let cycle = effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["cyc"]))
            .expect_err("self-cycle must error");
        assert!(cycle.to_string().contains("cycle at 'cyc'"), "unexpected cycle error: {cycle}");

        let missing = effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["dang"]))
            .expect_err("dangling parent must error");
        assert!(
            missing.to_string().contains("'ghost' was not found"),
            "unexpected missing error: {missing}",
        );

        // The first corrupt seed in listing order decides the error, regardless of result-set order.
        let cyc_first =
            effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["cyc", "dang"]))
                .expect_err("mixed corrupt batch must error");
        assert!(cyc_first.to_string().contains("cycle at 'cyc'"), "cyc-first: {cyc_first}");
        let dang_first =
            effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["dang", "cyc"]))
                .expect_err("mixed corrupt batch must error");
        assert!(
            dang_first.to_string().contains("'ghost' was not found"),
            "dang-first: {dang_first}",
        );

        // A healthy seed alongside a corrupt one still fails the whole batch.
        let mixed =
            effective_snapshot_totals_batch(&mut *client, &adapter, &seed(&["good", "dang"]))
                .expect_err("healthy + corrupt must error");
        assert!(mixed.to_string().contains("'ghost' was not found"), "good+dang: {mixed}");

        // The single-snapshot readers answer the same damage with the same words.
        for (seed_id, expected) in [("cyc", cycle.to_string()), ("dang", missing.to_string())] {
            let map = materialize_visible_snapshot_file_map(&mut *client, &adapter, seed_id)
                .expect_err("a corrupt chain must not yield a map");
            assert_eq!(map.to_string(), expected, "map of {seed_id}");
            let summary = effective_snapshot_summary(&mut *client, &adapter, seed_id)
                .expect_err("a corrupt chain must not yield a summary");
            assert_eq!(summary.to_string(), expected, "summary of {seed_id}");
        }
    }

    /// A throwaway migrated schema on the live database, dropped when the guard goes.
    fn live_adapter(prefix: &str) -> (PostgresBaselineAdapter, TestSchemaGuard, String) {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema(prefix);
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();
        (adapter, guard, schema)
    }

    fn sql_state(error: &postgres::Error) -> Option<String> {
        error.as_db_error().map(|db| db.code().code().to_owned())
    }

    /// Rows whose parent is not in the catalogue: the dangling links compaction must never leave.
    fn dangling_parents(adapter: &PostgresBaselineAdapter) -> i64 {
        let snapshots = adapter.table("snapshots");
        adapter
            .connect()
            .unwrap()
            .query_one(
                &format!(
                    "SELECT count(*) FROM {snapshots} s
                      WHERE s.parent_snapshot_id IS NOT NULL
                        AND NOT EXISTS (SELECT 1 FROM {snapshots} p WHERE p.id = s.parent_snapshot_id)"
                ),
                &[],
            )
            .unwrap()
            .get(0)
    }

    fn publish_plain(
        adapter: &PostgresBaselineAdapter,
        snapshot: Snapshot,
        documents: &[IndexedDocument],
    ) {
        adapter
            .publish_snapshot(&snapshot, &SnapshotPublishMetadata::default(), documents)
            .unwrap();
    }

    /// The parent link goes on a schema that already holds a dangling row, and still bites.
    ///
    /// The validating form of the same `ALTER` is tried first as the control: it fails on the very
    /// row the migration must tolerate, so a migration that dropped `NOT VALID` would roll back.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_adds_the_parent_link_without_validating_old_rows() {
        let (adapter, _guard, schema) = live_adapter("pfk");
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshots DROP CONSTRAINT snapshots_parent_fk;
                 INSERT INTO {schema}.snapshots (id, corpus, parent_snapshot_id)
                     VALUES ('dang', 'workspace-code', 'ghost')"
            ))
            .unwrap();
        assert_eq!(dangling_parents(&adapter), 1, "control: the dangling row is counted");

        let validated = client
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshots ADD CONSTRAINT snapshots_parent_fk_v
                     FOREIGN KEY (parent_snapshot_id) REFERENCES {schema}.snapshots(id)
                     ON DELETE RESTRICT"
            ))
            .expect_err("control: a validating add must fail on the dangling row");
        assert_eq!(sql_state(&validated).as_deref(), Some("23503"), "{validated}");

        adapter.migrate_storage().expect("the migration tolerates the dangling row");
        let row = client
            .query_one(
                "SELECT convalidated, confdeltype::TEXT FROM pg_constraint
                  WHERE conname = 'snapshots_parent_fk' AND conrelid = to_regclass($1)",
                &[&adapter.table("snapshots")],
            )
            .unwrap();
        assert!(!row.get::<_, bool>(0), "the key must be added without validating old rows");
        assert_eq!(row.get::<_, String>(1), "r", "the key must restrict deletes");

        let dangling = client
            .execute(
                &format!(
                    "INSERT INTO {schema}.snapshots (id, corpus, parent_snapshot_id)
                     VALUES ('x', 'workspace-code', 'ghost2')"
                ),
                &[],
            )
            .expect_err("a new dangling link must be refused");
        assert_eq!(sql_state(&dangling).as_deref(), Some("23503"), "{dangling}");

        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        publish_plain(
            &adapter,
            Snapshot::new("p", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        publish_plain(
            &adapter,
            Snapshot::new("c", CorpusId::WorkspaceCode).with_parent("p"),
            std::slice::from_ref(&document),
        );
        let parent_delete = client
            .execute(&format!("DELETE FROM {schema}.snapshots WHERE id = 'p'"), &[])
            .expect_err("the parent of a live child must not be deletable");
        assert_eq!(sql_state(&parent_delete).as_deref(), Some("23503"), "{parent_delete}");

        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT)
        );
        assert!(adapter.parent_link_enforced().unwrap());
        client
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshots DROP CONSTRAINT snapshots_parent_fk"
            ))
            .unwrap();
        assert!(!adapter.parent_link_enforced().unwrap(), "a schema without the key must say so");
    }

    /// A publish naming a parent deleted before it is refused by name and writes nothing.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_publish_after_the_delete_is_refused_by_name() {
        let (adapter, _guard, schema) = live_adapter("pubdel");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        publish_plain(
            &adapter,
            Snapshot::new("d", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!("DELETE FROM {schema}.snapshots WHERE id = 'd'"))
            .expect("a snapshot without children is deletable");

        let error = adapter
            .publish_snapshot(
                &Snapshot::new("c", CorpusId::WorkspaceCode).with_parent("d"),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&document),
            )
            .expect_err("a publish over a deleted parent must be refused");
        assert_eq!(error.reason_code(), Some("parent_snapshot_missing"), "{error}");
        assert!(error.to_string().contains("'d'"), "the refusal names the parent: {error}");
        let rows: i64 = adapter
            .connect()
            .unwrap()
            .query_one(&format!("SELECT count(*) FROM {schema}.snapshots WHERE id = 'c'"), &[])
            .unwrap()
            .get(0);
        assert_eq!(rows, 0, "the refused publish must leave no row behind");
    }

    /// `m1←m2←m3←m4`: `m2` deletes a file of `m1`, `m4` deletes a file of `m3`, and `src/X.bsl`
    /// lives under two roots, one of them changed in `m3`.
    fn publish_four_link_chain(adapter: &PostgresBaselineAdapter) {
        let configuration =
            |path: &str, hash: &str| indexed_document("code", path, "S", 1, hash, hash);
        let extension = |path: &str, hash: &str| IndexedDocument {
            root_id: "Расш".to_owned(),
            ..indexed_document("code", path, "S", 1, hash, hash)
        };
        let x_cfg = configuration("src/X.bsl", "x-cfg-1");
        let x_ext = extension("src/X.bsl", "x-ext-1");
        let a = configuration("src/A.bsl", "a-1");
        let b = configuration("src/B.bsl", "b-1");
        let c = configuration("src/C.bsl", "c-1");
        let x_cfg_2 = configuration("src/X.bsl", "x-cfg-2");
        publish_plain(
            adapter,
            Snapshot::new("m1", CorpusId::WorkspaceCode),
            &[x_cfg.clone(), x_ext.clone(), a, b.clone()],
        );
        publish_plain(
            adapter,
            Snapshot::new("m2", CorpusId::WorkspaceCode).with_parent("m1"),
            &[x_cfg, x_ext.clone(), b.clone()],
        );
        publish_plain(
            adapter,
            Snapshot::new("m3", CorpusId::WorkspaceCode).with_parent("m2"),
            &[x_cfg_2.clone(), x_ext.clone(), b.clone(), c],
        );
        publish_plain(
            adapter,
            Snapshot::new("m4", CorpusId::WorkspaceCode).with_parent("m3"),
            &[x_cfg_2, x_ext, b],
        );
    }

    /// The visible map rebuilt from one-snapshot-at-a-time reads, folded by the same rule.
    fn fold_of_simple_reads(
        adapter: &PostgresBaselineAdapter,
        snapshot_id: &str,
    ) -> std::collections::BTreeMap<VisibleFileKey, VisibleSnapshotFile> {
        let mut client = adapter.connect().unwrap();
        let mut ancestry = Vec::new();
        let mut current = Some(snapshot_id.to_owned());
        while let Some(id) = current.take() {
            current = client
                .query_one(
                    &format!(
                        "SELECT parent_snapshot_id FROM {} WHERE id = $1",
                        adapter.table("snapshots")
                    ),
                    &[&id],
                )
                .unwrap()
                .get(0);
            ancestry.push(id);
        }
        let mut files = HashMap::new();
        let mut deletions = HashMap::new();
        for id in &ancestry {
            let own_files: Vec<VisibleSnapshotFile> = client
                .query(
                    &format!(
                        "SELECT collection, root_id, path, file_fingerprint, document_count,
                                file_object_id
                           FROM {} WHERE snapshot_id = $1",
                        adapter.table("snapshot_files")
                    ),
                    &[id],
                )
                .unwrap()
                .into_iter()
                .map(|row| VisibleSnapshotFile {
                    collection: row.get(0),
                    root_id: row.get(1),
                    path: row.get(2),
                    file_fingerprint: row.get(3),
                    document_count: row.get::<_, i32>(4) as usize,
                    file_object_id: row.get(5),
                })
                .collect();
            files.insert(id.clone(), own_files);
            let own_deletions: Vec<VisibleFileKey> = client
                .query(
                    &format!(
                        "SELECT collection, root_id, path FROM {} WHERE snapshot_id = $1",
                        adapter.table("snapshot_deletions")
                    ),
                    &[id],
                )
                .unwrap()
                .into_iter()
                .map(|row| (row.get(0), row.get(1), row.get(2)))
                .collect();
            deletions.insert(id.clone(), own_deletions);
        }
        fold_visible_files(&ancestry, &mut files, &mut deletions)
    }

    type MapView = Vec<(VisibleFileKey, String, usize, String)>;

    fn map_view(map: &std::collections::BTreeMap<VisibleFileKey, VisibleSnapshotFile>) -> MapView {
        map.iter()
            .map(|(key, file)| {
                (
                    key.clone(),
                    file.file_fingerprint.clone(),
                    file.document_count,
                    file.file_object_id.clone(),
                )
            })
            .collect()
    }

    /// The map read in one statement is the fold of the rows, and damage is reported, not hidden.
    ///
    /// The deletion two levels up and the path under two roots are what a fold reading ancestors'
    /// files without their deletions, or keying without the root, gets wrong; `ghost-seed` is what
    /// a recursion seeded from `snapshots` turns into an empty map.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_single_statement_map_equals_the_fold_of_the_rows() {
        let (adapter, _guard, schema) = live_adapter("onemap");
        publish_four_link_chain(&adapter);
        let mut client = adapter.connect().unwrap();
        let deletions: Vec<(String, String)> = client
            .query(
                &format!(
                    "SELECT snapshot_id, path FROM {schema}.snapshot_deletions ORDER BY snapshot_id"
                ),
                &[],
            )
            .unwrap()
            .into_iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect();
        assert_eq!(
            deletions,
            vec![
                ("m2".to_owned(), "src/A.bsl".to_owned()),
                ("m4".to_owned(), "src/C.bsl".to_owned())
            ],
            "the fixture must delete on two levels"
        );

        for snapshot_id in ["m4", "m2"] {
            let map =
                materialize_visible_snapshot_file_map(&mut *client, &adapter, snapshot_id).unwrap();
            assert_eq!(
                map_view(&map),
                map_view(&fold_of_simple_reads(&adapter, snapshot_id)),
                "{snapshot_id}"
            );
        }
        let m4 = materialize_visible_snapshot_file_map(&mut *client, &adapter, "m4").unwrap();
        let roots: Vec<&str> = m4
            .keys()
            .filter(|(_, _, path)| path == "src/X.bsl")
            .map(|(_, root, _)| root.as_str())
            .collect();
        assert_eq!(roots, vec!["", "Расш"], "one path under two roots is two files");
        assert!(!m4.keys().any(|(_, _, path)| path == "src/A.bsl" || path == "src/C.bsl"));

        client
            .batch_execute(&format!(
                "ALTER TABLE {schema}.snapshots DROP CONSTRAINT snapshots_parent_fk;
                 INSERT INTO {schema}.snapshots (id, corpus, parent_snapshot_id)
                     VALUES ('cyc', 'workspace-code', 'cyc'), ('dang', 'workspace-code', 'ghost')"
            ))
            .unwrap();
        for (seed, expected) in [
            ("cyc", "snapshot parent chain contains cycle at 'cyc'"),
            ("dang", "snapshot 'ghost' was not found"),
            ("ghost-seed", "snapshot 'ghost-seed' was not found"),
        ] {
            let error = materialize_visible_snapshot_file_map(&mut *client, &adapter, seed)
                .expect_err("damage must be reported, not read as an empty map");
            assert_eq!(error.to_string(), format!("external baseline error: {expected}"), "{seed}");
        }
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn reading_the_map_takes_one_statement() {
        let (adapter, _guard, _schema) = live_adapter("onestmt");
        publish_four_link_chain(&adapter);
        let mut client = adapter.connect().unwrap();
        MAP_READ_STATEMENTS.with(|cell| cell.set(0));
        let map = materialize_visible_snapshot_file_map(&mut *client, &adapter, "m4").unwrap();
        assert!(!map.is_empty());
        assert_eq!(
            MAP_READ_STATEMENTS.with(|cell| cell.get()),
            1,
            "a map read in several statements can mix committed states of the chain"
        );
    }

    /// The catalogue's `created_at` reads back as the row's instant whatever the session says.
    ///
    /// The control is `::TEXT` in the very same session, which comes out as
    /// `16/10/2026 12:34:56.789012 MSK` and parses to nothing — the reading that makes every
    /// snapshot of a branch but its newest look expired.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_catalog_reports_created_at_in_rfc3339_utc_under_any_session_settings() {
        let (adapter, _guard, schema) = live_adapter("catalog");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        adapter
            .publish_snapshot(
                &Snapshot::new("dated", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata {
                    branch: Some("develop".to_owned()),
                    ..Default::default()
                },
                std::slice::from_ref(&document),
            )
            .unwrap();
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "UPDATE {schema}.snapshots
                    SET created_at = '2026-10-16 09:34:56.789012+00'::TIMESTAMPTZ"
            ))
            .unwrap();

        let mut tx = client.transaction().unwrap();
        tx.batch_execute("SET LOCAL TimeZone = 'Europe/Moscow'; SET LOCAL DateStyle = 'SQL, DMY'")
            .unwrap();
        let catalog = load_snapshot_catalog(&mut tx, &adapter).unwrap();
        let (micros, as_text): (i64, String) = {
            let row = tx
                .query_one(
                    &format!(
                        "SELECT (extract(epoch FROM created_at) * 1000000)::BIGINT,
                                created_at::TEXT
                           FROM {schema}.snapshots WHERE id = 'dated'"
                    ),
                    &[],
                )
                .unwrap();
            (row.get(0), row.get(1))
        };
        tx.commit().unwrap();

        assert_eq!(catalog.snapshots.len(), 1);
        let created_at = &catalog.snapshots[0].created_at;
        assert_eq!(created_at, "2026-10-16T09:34:56.789012Z");
        let parsed = project_model::parse_timestamp_utc(created_at)
            .unwrap_or_else(|| panic!("the catalogue's time must parse: {created_at}"));
        assert_eq!(parsed.timestamp_micros(), micros, "the same instant as the row");
        assert_eq!(
            project_model::parse_timestamp_utc(&as_text),
            None,
            "control: the session's own text form must not parse, or this proves nothing: {as_text}"
        );
        assert_eq!(catalog.heads.len(), 1);
        assert_eq!(catalog.heads[0].snapshot_id, "dated");
        assert_eq!(catalog.snapshots[0].branch.as_deref(), Some("develop"));
    }

    /// The catalogue is every snapshot, not a page of them: a schema with more than the listing's
    /// ceiling of 200 is exactly the one that needs compacting.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn the_catalog_is_not_bounded_by_the_listing_limit() {
        let (adapter, _guard, schema) = live_adapter("catalog201");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.snapshots (id, corpus, branch)
                 SELECT 's' || lpad(n::TEXT, 3, '0'), 'workspace-code', 'develop'
                   FROM generate_series(1, 201) AS n"
            ))
            .unwrap();

        assert_eq!(
            adapter.list_snapshots(None, None, None, 1000).unwrap().len(),
            200,
            "control: the listing stops at 200, so a catalogue read through it would miss one"
        );
        let catalog = adapter.snapshot_catalog().unwrap();
        assert_eq!(catalog.snapshots.len(), 201);
        assert!(catalog.snapshots.iter().any(|snapshot| snapshot.snapshot_id == "s201"));
    }

    /// A schema without `serving_semantic` (no `vector` extension) is measured over the tables it
    /// has and names the one it lacks.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_footprint_names_the_tables_that_are_absent() {
        let (adapter, _guard, schema) = live_adapter("footabs");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        publish_plain(
            &adapter,
            Snapshot::new("a", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        let names =
            |footprint: &crate::external_baseline::BaselineServingFootprint| -> Vec<String> {
                footprint.tables.iter().map(|table| table.table.clone()).collect()
            };

        let complete = adapter.serving_footprint().unwrap();
        assert!(complete.missing.is_empty(), "control: with the table nothing is missing");
        assert_eq!(
            names(&complete),
            ["serving_lexical", "serving_semantic", "snapshot_files", "snapshot_deletions"]
        );
        assert_eq!(complete.tables[0].rows_by_snapshot.get("a"), Some(&1));

        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!("DROP TABLE {schema}.serving_semantic"))
            .unwrap();
        let without = adapter.serving_footprint().unwrap();
        assert_eq!(without.missing, vec!["serving_semantic"]);
        assert_eq!(names(&without), ["serving_lexical", "snapshot_files", "snapshot_deletions"]);
    }

    fn embed_all(adapter: &PostgresBaselineAdapter, documents: &[&IndexedDocument]) {
        let mut embeddings: Vec<(String, Vec<f32>)> = Vec::new();
        for document in documents {
            let key = crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                "",
                &document.text,
            );
            if !embeddings.iter().any(|(known, _)| *known == key) {
                let seed = embeddings.len() as f32;
                embeddings.push((key, vec![1.0, seed, 0.5, -seed]));
            }
        }
        adapter.store_embeddings("model", 4, &embeddings).unwrap();
    }

    /// Everything a reader of one snapshot can observe, in a comparable form.
    fn observe_snapshot(adapter: &PostgresBaselineAdapter, snapshot_id: &str) -> Vec<String> {
        let mut client = adapter.connect().unwrap();
        let map =
            materialize_visible_snapshot_file_map(&mut *client, adapter, snapshot_id).unwrap();
        let sorted = |mut items: Vec<String>| {
            items.sort();
            items
        };
        let documents = adapter
            .load_snapshot_documents(&Snapshot::new(snapshot_id, CorpusId::WorkspaceCode))
            .unwrap();
        let manifest = adapter.load_baseline_manifest(snapshot_id).unwrap();
        let lexical = adapter.lexical_search_baseline(snapshot_id, "text", None, 100).unwrap();
        let semantic = adapter
            .semantic_search_baseline(snapshot_id, &[1.0, 0.0, 0.5, 0.0], "model", 4, None, 100)
            .unwrap();
        assert!(!lexical.is_empty() && !semantic.is_empty(), "{snapshot_id} must be searchable");
        vec![
            format!("{:?}", map_view(&map)),
            format!("{:?}", sorted(documents.iter().map(|d| format!("{d:?}")).collect())),
            format!(
                "{:?} {:?}",
                manifest.snapshot_fingerprint,
                sorted(manifest.files.iter().map(|f| format!("{f:?}")).collect())
            ),
            format!("{:?}", sorted(lexical.iter().map(|h| format!("{h:?}")).collect())),
            format!("{:?}", sorted(semantic.iter().map(|h| format!("{h:?}")).collect())),
        ]
    }

    fn query_strings(adapter: &PostgresBaselineAdapter, sql: &str) -> Vec<String> {
        adapter
            .connect()
            .unwrap()
            .query(sql, &[])
            .unwrap()
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect()
    }

    /// `r1←r2←q`: `q` overrides `A` and deletes `B` of its ancestors, `r2` deletes `C` of `r1`,
    /// and `X` lives under two roots.
    ///
    /// The two deletions are the controls: a copy of the ancestors' rows that ignored `r2`'s
    /// deletions would bring `C` back into `q`, and one that ignored `q`'s own would count one
    /// inherited file more and add a row under a key `q` deletes.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn making_a_snapshot_standalone_keeps_it_observably_equal() {
        let (adapter, _guard, schema) = live_adapter("flatten");
        let doc = |path: &str, content: &str| {
            indexed_document("code", path, "S", 1, content, &format!("text {content}"))
        };
        let a1 = doc("src/A.bsl", "a1");
        let a2 = doc("src/A.bsl", "a2");
        let b = doc("src/B.bsl", "b1");
        let c = doc("src/C.bsl", "c1");
        let x = doc("src/X.bsl", "x1");
        let xe = IndexedDocument { root_id: "Расш".to_owned(), ..doc("src/X.bsl", "x-ext") };
        embed_all(&adapter, &[&a1, &a2, &b, &c, &x, &xe]);
        let chain = [
            ("r1", None, vec![a1.clone(), b.clone(), c, x.clone(), xe.clone()]),
            ("r2", Some("r1"), vec![a1, b, x.clone(), xe.clone()]),
            ("q", Some("r2"), vec![a2, x, xe]),
        ];
        for (id, parent, documents) in &chain {
            let mut snapshot = Snapshot::new(*id, CorpusId::WorkspaceCode);
            if let Some(parent) = parent {
                snapshot = snapshot.with_parent(*parent);
            }
            publish_plain(&adapter, snapshot, documents);
            adapter.populate_serving_semantic(id, "model", 4).unwrap();
        }
        let q_deletions = query_strings(
            &adapter,
            &format!("SELECT path FROM {schema}.snapshot_deletions WHERE snapshot_id = 'q'"),
        );
        assert_eq!(q_deletions, vec!["src/B.bsl"], "q must delete an ancestor's file");

        let others = |adapter: &PostgresBaselineAdapter| {
            query_strings(
                adapter,
                &format!(
                    "SELECT s.id || ' ' || s.xmin::TEXT || ' '
                            || (SELECT count(*) FROM {schema}.serving_lexical l WHERE l.snapshot_id = s.id)
                            || ' '
                            || (SELECT count(*) FROM {schema}.serving_semantic m WHERE m.snapshot_id = s.id)
                       FROM {schema}.snapshots s WHERE s.id <> 'q' ORDER BY s.id"
                ),
            )
        };
        let own_before = query_strings(
            &adapter,
            &format!("SELECT path FROM {schema}.snapshot_files WHERE snapshot_id = 'q'"),
        )
        .len();
        let map_before = {
            let mut client = adapter.connect().unwrap();
            materialize_visible_snapshot_file_map(&mut *client, &adapter, "q").unwrap().len()
        };
        let observed = observe_snapshot(&adapter, "q");
        let others_before = others(&adapter);

        let outcome = adapter.flatten_snapshot("q").unwrap();
        assert_eq!(
            outcome,
            crate::external_baseline::FlattenOutcome::Flattened {
                inherited_files: map_before - own_before
            }
        );
        assert_eq!(map_before - own_before, 2, "X under both roots is inherited, B and C are not");
        let parent = query_strings(
            &adapter,
            &format!(
                "SELECT coalesce(parent_snapshot_id, '-') FROM {schema}.snapshots WHERE id = 'q'"
            ),
        );
        assert_eq!(parent, vec!["-"]);
        assert_eq!(observe_snapshot(&adapter, "q"), observed, "q must serve what it served");
        let resurrected = query_strings(
            &adapter,
            &format!(
                "SELECT f.path FROM {schema}.snapshot_files f
                   JOIN {schema}.snapshot_deletions d
                     ON d.snapshot_id = f.snapshot_id AND d.collection = f.collection
                    AND d.root_id = f.root_id AND d.path = f.path
                  WHERE f.snapshot_id = 'q'"
            ),
        );
        assert!(resurrected.is_empty(), "no row under a key q deletes: {resurrected:?}");
        assert_eq!(others(&adapter), others_before, "nothing else is touched");
        assert_eq!(
            adapter.flatten_snapshot("q").unwrap(),
            crate::external_baseline::FlattenOutcome::AlreadyStandalone
        );
        assert_eq!(
            adapter.flatten_snapshot("nobody").unwrap(),
            crate::external_baseline::FlattenOutcome::Missing
        );
    }

    /// Deleting `x_y` takes every row it owns and its own completeness mark — and not the mark
    /// of `x-y`, which a `LIKE` on the id would also match.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn deleting_a_snapshot_removes_only_its_own_marker() {
        let (adapter, _guard, schema) = live_adapter("delmark");
        let a = indexed_document("code", "src/A.bsl", "A", 1, "a", "text a");
        let b = indexed_document("code", "src/B.bsl", "B", 1, "b", "text b");
        embed_all(&adapter, &[&a, &b]);
        // The publisher claims the identity before it writes semantics; the exact key of a
        // completeness mark is built from it.
        adapter.ensure_embedding_identity("model", 4).unwrap();
        publish_plain(&adapter, Snapshot::new("p", CorpusId::WorkspaceCode), &[a.clone(), b]);
        for id in ["x_y", "x-y"] {
            publish_plain(
                &adapter,
                Snapshot::new(id, CorpusId::WorkspaceCode).with_parent("p"),
                std::slice::from_ref(&a),
            );
        }
        for id in ["p", "x_y", "x-y"] {
            adapter.populate_serving_semantic(id, "model", 4).unwrap();
        }
        let like = query_strings(
            &adapter,
            &format!(
                "SELECT setting FROM {schema}._schema_metadata_
                  WHERE setting LIKE 'semantic_publication_complete:x_y:%'"
            ),
        );
        assert_eq!(like.len(), 2, "control: a pattern on x_y matches x-y too: {like:?}");
        let owned = |id: &str| -> Vec<String> {
            [
                "snapshot_files",
                "snapshot_deletions",
                "serving_lexical",
                "serving_semantic",
                "snapshot_heads",
            ]
            .iter()
            .map(|table| {
                let count: i64 = adapter
                    .connect()
                    .unwrap()
                    .query_one(
                        &format!("SELECT count(*) FROM {schema}.{table} WHERE snapshot_id = $1"),
                        &[&id],
                    )
                    .unwrap()
                    .get(0);
                format!("{table}={count}")
            })
            .collect()
        };
        assert_eq!(
            owned("x_y"),
            vec![
                "snapshot_files=0",
                "snapshot_deletions=1",
                "serving_lexical=1",
                "serving_semantic=1",
                "snapshot_heads=0"
            ],
            "the snapshot must own rows for the deletion to remove"
        );

        assert_eq!(
            adapter.delete_snapshot("x_y").unwrap(),
            crate::external_baseline::DeleteOutcome::Deleted
        );
        assert!(owned("x_y").iter().all(|entry| entry.ends_with("=0")), "{:?}", owned("x_y"));
        let mut client = adapter.connect().unwrap();
        assert!(!semantic_publication_complete(&mut *client, &adapter, "x_y", "model", 4).unwrap());
        assert!(
            semantic_publication_complete(&mut *client, &adapter, "x-y", "model", 4).unwrap(),
            "the mark of a different snapshot must stay"
        );
        assert_eq!(
            adapter.delete_snapshot("x_y").unwrap(),
            crate::external_baseline::DeleteOutcome::Missing
        );
    }

    /// A parent made standalone while its child's semantics are being computed fails that
    /// publish loudly instead of letting it copy from a changed parent.
    ///
    /// The control flattens an unrelated snapshot from the same callback: that publish goes
    /// through and marks itself complete, so the refusal comes from the parent's change alone.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn making_a_parent_standalone_during_a_child_semantic_publish_is_refused() {
        let (adapter, _guard, _schema) = live_adapter("flatsem");
        let config = adapter.config().clone();
        let a = indexed_document("code", "src/A.bsl", "A", 1, "a", "text a");
        let b = indexed_document("code", "src/B.bsl", "B", 1, "b", "text b");
        let c = indexed_document("code", "src/C.bsl", "C", 1, "c", "text c");
        embed_all(&adapter, &[&a, &b, &c]);
        publish_plain(
            &adapter,
            Snapshot::new("r", CorpusId::WorkspaceCode),
            std::slice::from_ref(&a),
        );
        publish_plain(
            &adapter,
            Snapshot::new("q", CorpusId::WorkspaceCode).with_parent("r"),
            &[a.clone(), b.clone()],
        );
        for id in ["c", "c2"] {
            publish_plain(
                &adapter,
                Snapshot::new(id, CorpusId::WorkspaceCode).with_parent("q"),
                &[a.clone(), b.clone(), c.clone()],
            );
        }
        publish_plain(
            &adapter,
            Snapshot::new("u", CorpusId::WorkspaceCode),
            std::slice::from_ref(&a),
        );
        publish_plain(
            &adapter,
            Snapshot::new("w", CorpusId::WorkspaceCode).with_parent("u"),
            std::slice::from_ref(&b),
        );
        for id in ["r", "q"] {
            adapter.populate_serving_semantic(id, "model", 4).unwrap();
        }

        let compactor = PostgresBaselineAdapter::new(config).unwrap();
        let flatten_on_plan = |target: &'static str| {
            let compactor = compactor.clone();
            let once = std::cell::Cell::new(true);
            move |event: crate::external_baseline::SemanticPublishProgress| {
                if matches!(event, crate::external_baseline::SemanticPublishProgress::Plan { .. })
                    && once.replace(false)
                {
                    assert!(matches!(
                        compactor.flatten_snapshot(target).unwrap(),
                        crate::external_baseline::FlattenOutcome::Flattened { .. }
                    ));
                }
            }
        };

        let unrelated = flatten_on_plan("w");
        adapter
            .populate_serving_semantic_with_progress("c2", "model", 4, Some(&unrelated))
            .expect("control: flattening an unrelated snapshot does not disturb the publish");
        let mut client = adapter.connect().unwrap();
        assert!(semantic_publication_complete(&mut *client, &adapter, "c2", "model", 4).unwrap());

        let parent = flatten_on_plan("q");
        let error = adapter
            .populate_serving_semantic_with_progress("c", "model", 4, Some(&parent))
            .expect_err("a plan copied from a parent changed since must not be served");
        assert_eq!(error.reason_code(), Some("snapshot_republished_while_publishing"), "{error}");
        assert!(!semantic_publication_complete(&mut *client, &adapter, "c", "model", 4).unwrap());
    }

    /// A snapshot row another session changed after the standalone copy took its view is
    /// refused by name, and nothing of the copy stays.
    ///
    /// The other session holds the row before the copy starts, so the copy's view predates the
    /// change by construction: it waits on the row lock, which the test observes in
    /// `pg_stat_activity` rather than by time. The control rolls the other session back instead
    /// of committing: the same copy then goes through, so the refusal comes from the committed
    /// change alone.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_snapshot_changed_while_being_made_standalone_is_refused_by_name() {
        let (adapter, _guard, schema) = live_adapter("flatconf");
        let a = indexed_document("code", "src/A.bsl", "A", 1, "a", "text a");
        let b = indexed_document("code", "src/B.bsl", "B", 1, "b", "text b");
        publish_plain(
            &adapter,
            Snapshot::new("r", CorpusId::WorkspaceCode),
            std::slice::from_ref(&a),
        );
        for id in ["q", "q2"] {
            publish_plain(
                &adapter,
                Snapshot::new(id, CorpusId::WorkspaceCode).with_parent("r"),
                &[a.clone(), b.clone()],
            );
        }
        let snapshots = adapter.table("snapshots");
        let snapshot_files = adapter.table("snapshot_files");
        let own_rows = |client: &mut postgres::Client, id: &str| -> i64 {
            client
                .query_one(
                    &format!("SELECT count(*) FROM {snapshot_files} WHERE snapshot_id = $1"),
                    &[&id],
                )
                .unwrap()
                .get(0)
        };
        let mut observer = adapter.connect().unwrap();
        let rows_before = own_rows(&mut observer, "q");

        let mut flatten_while_held = |id: &'static str, commit: bool| {
            let mut holder = adapter.connect().unwrap();
            let mut hold = holder.transaction().unwrap();
            hold.execute(
                &format!("UPDATE {snapshots} SET created_at = created_at WHERE id = $1"),
                &[&id],
            )
            .unwrap();
            let compactor = adapter.clone();
            let flatten = std::thread::spawn(move || compactor.flatten_snapshot(id));
            loop {
                let waiting: i64 = observer
                    .query_one(
                        "SELECT count(*) FROM pg_stat_activity
                         WHERE wait_event_type = 'Lock'
                           AND position($1 in query) > 0
                           AND position('FOR UPDATE' in query) > 0",
                        &[&schema],
                    )
                    .unwrap()
                    .get(0);
                if waiting > 0 {
                    break;
                }
                assert!(!flatten.is_finished(), "the copy must wait on the held row");
            }
            if commit {
                hold.commit().unwrap();
            } else {
                hold.rollback().unwrap();
            }
            flatten.join().unwrap()
        };

        assert!(matches!(
            flatten_while_held("q2", false).expect("control: a rolled-back change is no conflict"),
            crate::external_baseline::FlattenOutcome::Flattened { .. }
        ));

        let error = flatten_while_held("q", true)
            .expect_err("a copy whose view predates a committed change must not land");
        assert_eq!(error.reason_code(), Some("snapshot_changed_while_compacting"), "{error}");
        let parent: Option<String> = observer
            .query_one(&format!("SELECT parent_snapshot_id FROM {snapshots} WHERE id = 'q'"), &[])
            .unwrap()
            .get(0);
        assert_eq!(parent.as_deref(), Some("r"), "the refused snapshot keeps its parent");
        assert_eq!(own_rows(&mut observer, "q"), rows_before, "no inherited row stays");
    }

    /// A head that moved onto a snapshot after planning keeps it.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_snapshot_that_became_a_head_is_not_deleted() {
        let (adapter, _guard, schema) = live_adapter("delhead");
        let a = indexed_document("code", "src/A.bsl", "A", 1, "a", "text a");
        publish_plain(
            &adapter,
            Snapshot::new("d", CorpusId::WorkspaceCode),
            std::slice::from_ref(&a),
        );
        let mut client = adapter.connect().unwrap();
        client
            .batch_execute(&format!(
                "INSERT INTO {schema}.snapshot_heads (corpus, branch, snapshot_id)
                 VALUES ('workspace-code', 'develop', 'd')"
            ))
            .unwrap();

        assert_eq!(
            adapter.delete_snapshot("d").unwrap(),
            crate::external_baseline::DeleteOutcome::IsHead
        );
        let count = |client: &mut PgPooledConnection, table: &str, column: &str| -> i64 {
            client
                .query_one(
                    &format!("SELECT count(*) FROM {schema}.{table} WHERE {column} = 'd'"),
                    &[],
                )
                .unwrap()
                .get(0)
        };
        assert_eq!(count(&mut client, "snapshots", "id"), 1);
        assert_eq!(count(&mut client, "snapshot_heads", "snapshot_id"), 1);

        // Control: a delete that does not look at the heads takes the head with it.
        client.batch_execute(&format!("DELETE FROM {schema}.snapshots WHERE id = 'd'")).unwrap();
        assert_eq!(count(&mut client, "snapshot_heads", "snapshot_id"), 0);
    }

    /// After compaction, `gc` takes the content only deleted snapshots used and nothing else.
    ///
    /// `C` of the deleted `d1` and `D` of the kept `h` share one content object: the
    /// collector must keep it, while the content of `A` and `B` as `d1` had them goes.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn gc_removes_content_objects_only_the_deleted_snapshots_used() {
        let (adapter, _guard, schema) = live_adapter("gccontent");
        let doc = |path: &str, hash: &str| {
            indexed_document("code", path, "S", 1, hash, &format!("text {hash}"))
        };
        let x = doc("src/X.bsl", "x-cfg");
        let xe = IndexedDocument { root_id: "Расш".to_owned(), ..doc("src/X.bsl", "x-ext") };
        let chain = [
            (
                "d1",
                None,
                "develop",
                vec![
                    doc("src/A.bsl", "a1"),
                    doc("src/B.bsl", "b1"),
                    doc("src/C.bsl", "shared"),
                    x.clone(),
                    xe.clone(),
                ],
            ),
            (
                "d2",
                Some("d1"),
                "develop",
                vec![doc("src/A.bsl", "a1"), doc("src/B.bsl", "b2"), x.clone(), xe.clone()],
            ),
            (
                "k1",
                Some("d2"),
                "develop",
                vec![doc("src/A.bsl", "a2"), doc("src/B.bsl", "b2"), x.clone(), xe.clone()],
            ),
            (
                "h",
                Some("k1"),
                "develop",
                vec![
                    doc("src/A.bsl", "a2"),
                    doc("src/B.bsl", "b2"),
                    x.clone(),
                    xe.clone(),
                    doc("src/D.bsl", "shared"),
                ],
            ),
            ("v1", None, "vendor", vec![doc("src/V.bsl", "v1")]),
            ("v2", Some("v1"), "vendor", vec![doc("src/V.bsl", "v2"), doc("src/W.bsl", "w1")]),
        ];
        let all: Vec<&IndexedDocument> =
            chain.iter().flat_map(|(_, _, _, docs)| docs.iter()).collect();
        embed_all(&adapter, &all);
        adapter.ensure_embedding_identity("model", 4).unwrap();
        for (id, parent, branch, documents) in &chain {
            let mut snapshot = Snapshot::new(*id, CorpusId::WorkspaceCode);
            if let Some(parent) = parent {
                snapshot = snapshot.with_parent(*parent);
            }
            adapter
                .publish_snapshot(
                    &snapshot,
                    &SnapshotPublishMetadata { branch: Some((*branch).to_owned()), commit: None },
                    documents,
                )
                .unwrap();
            adapter.populate_serving_semantic(id, "model", 4).unwrap();
        }
        let kept = ["k1", "h", "v1", "v2"];
        let documents = |adapter: &PostgresBaselineAdapter| -> Vec<String> {
            kept.iter()
                .map(|id| {
                    let mut docs: Vec<String> = adapter
                        .load_snapshot_documents(&Snapshot::new(*id, CorpusId::WorkspaceCode))
                        .unwrap()
                        .iter()
                        .map(|document| format!("{document:?}"))
                        .collect();
                    docs.sort();
                    format!("{id}: {docs:?}")
                })
                .collect()
        };

        assert!(matches!(
            adapter.flatten_snapshot("k1").unwrap(),
            crate::external_baseline::FlattenOutcome::Flattened { .. }
        ));
        for id in ["d2", "d1"] {
            assert_eq!(
                adapter.delete_snapshot(id).unwrap(),
                crate::external_baseline::DeleteOutcome::Deleted
            );
        }
        let before = documents(&adapter);
        let content = || {
            query_strings(
                &adapter,
                &format!("SELECT content_hash FROM {schema}.content_objects ORDER BY 1"),
            )
        };
        let content_before = content();

        let dry = adapter.garbage_collect(false).unwrap();
        // Items of an orphaned file object are not counted apart: they go with it by cascade.
        assert!(
            dry.orphan_file_objects > 0 && dry.orphan_semantic_embeddings > 0,
            "the deletion must leave orphaned file objects and embeddings: {dry:?}"
        );
        assert_eq!(dry.orphan_content_objects, 2, "{dry:?}");
        assert_eq!(content(), content_before, "a dry-run deletes nothing");

        let executed = adapter.garbage_collect(true).unwrap();
        assert_eq!(executed.deleted_content_objects, 2, "{executed:?}");
        let gone: Vec<&String> =
            content_before.iter().filter(|hash| !content().contains(hash)).collect();
        assert_eq!(gone, vec!["a1", "b1"], "only the deleted snapshots' content goes");
        assert!(content().contains(&"shared".to_owned()), "content shared with h stays");
        assert_eq!(documents(&adapter), before, "the kept snapshots read back the same");
        assert_eq!(adapter.garbage_collect(false).unwrap().orphan_content_objects, 0);
    }

    fn adapter_with_explicit_pool_max(max: u32) -> PostgresBaselineAdapter {
        let config = ExternalBaselineConfig::postgres("postgres://127.0.0.1:1/bsl".to_owned());
        let pg_config = config.connection.parse().unwrap();
        let timeout = connection_timeout(&pg_config);
        PostgresBaselineAdapter::with_pool_max(
            config,
            "bsl_search".to_owned(),
            pg_config,
            timeout,
            max,
        )
        .unwrap()
    }

    #[test]
    fn postgres_pool_max_config_parses_values_and_rejects_invalid_ones() {
        use std::ffi::OsStr;

        assert_eq!(parse_postgres_pool_max(None).unwrap(), 4);
        for (raw, expected) in [("1", 1), ("2", 2), ("16", 16), (" 2 ", 2), ("007", 7)] {
            assert_eq!(parse_postgres_pool_max(Some(OsStr::new(raw))).unwrap(), expected, "{raw}");
        }
        for raw in ["", " ", "two", "0", "17", "-1", "1x", "99999999999999999999"] {
            assert_eq!(
                parse_postgres_pool_max(Some(OsStr::new(raw))),
                Err(PostgresPoolMaxError),
                "{raw}"
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                parse_postgres_pool_max(Some(OsStr::from_bytes(b"\xff"))),
                Err(PostgresPoolMaxError)
            );
        }
        assert_eq!(
            PostgresPoolMaxError.to_string(),
            "BSL_SEARCH_PG_POOL_MAX must be an integer in 1..=16"
        );
    }

    #[test]
    fn postgres_pool_max_config_applies_to_the_constructed_pool() {
        assert_eq!(adapter_with_explicit_pool_max(2).pool.max_size(), 2);
        assert_eq!(adapter_with_explicit_pool_max(4).pool.max_size(), 4);
    }

    #[test]
    fn postgres_pool_max_config_caches_the_first_value_for_the_process() {
        const CHILD: &str = "BSL_POOL_MAX_CACHE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "external_baseline::postgres::tests::postgres_pool_max_config_caches_the_first_value_for_the_process",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(POSTGRES_POOL_MAX_ENV, "2")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        assert_eq!(postgres_pool_max().unwrap(), 2);
        std::env::set_var(POSTGRES_POOL_MAX_ENV, "5");
        assert_eq!(postgres_pool_max().unwrap(), 2, "the first accessor value is cached");
    }

    #[test]
    #[ignore = "необязательный тест: требует живую PostgreSQL; запуск: BSL_TEST_PG_URL=... cargo test -p bsl-search postgres_pool_max_live -- --ignored --test-threads=1"]
    fn postgres_pool_max_live_bounds_one_adapter() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema = unique_schema("pool");
        let config = ExternalBaselineConfig::postgres(url).with_schema(&schema);
        let pg_config = config.connection.parse().unwrap();
        let adapter = PostgresBaselineAdapter::with_pool_max(
            config,
            schema.clone(),
            pg_config,
            Duration::from_secs(5),
            2,
        )
        .unwrap();
        let guard = TestSchemaGuard { adapter: adapter.clone(), schema };
        adapter.migrate_storage().unwrap();

        let first = adapter.pool.get().unwrap();
        let second = adapter.pool.get().unwrap();
        let blocked = adapter.pool.get_timeout(Duration::from_millis(150));
        assert!(blocked.is_err(), "a third concurrent checkout must wait for a free connection");
        drop(first);
        let third = adapter.pool.get_timeout(Duration::from_secs(5)).unwrap();
        drop((second, third));

        // An independent adapter keeps its own limit.
        assert_eq!(adapter_with_explicit_pool_max(2).pool.max_size(), 2);
        drop(guard);
    }

    /// The production constructor, not the explicit builder, must apply the env limit.
    ///
    /// The accessor caches the first value for the process, so the only honest place to
    /// observe `new()` with a different environment is a child process.
    #[test]
    fn postgres_pool_max_config_wires_the_production_constructor() {
        const CHILD: &str = "BSL_POOL_MAX_CONSTRUCTOR_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "external_baseline::postgres::tests::postgres_pool_max_config_wires_the_production_constructor",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env(POSTGRES_POOL_MAX_ENV, "2")
                .env_remove("BSL_TEST_PG_URL")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            return;
        }
        assert_eq!(
            std::env::var_os(POSTGRES_POOL_MAX_ENV).as_deref(),
            Some(std::ffi::OsStr::new("2"))
        );
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1/bsl".to_owned(),
        ))
        .unwrap();
        assert_eq!(
            adapter.pool.max_size(),
            2,
            "the production constructor must take the limit from the environment"
        );
    }
    // --- Semantic HNSW: admin lifecycle, query path and DML-only publishing ---

    fn managed_hnsw_relation(schema: &str) -> String {
        format!("{schema}.idx_{schema}_serving_semantic_hnsw")
    }

    fn hnsw_index_definition(
        adapter: &PostgresBaselineAdapter,
        schema: &str,
    ) -> Option<(String, bool, bool, String, String)> {
        adapter
            .connect()
            .unwrap()
            .query_opt(
                "SELECT am.amname::TEXT, i.indisvalid, i.indisready,
                        pg_get_expr(i.indexprs, i.indrelid), pg_get_expr(i.indpred, i.indrelid)
                   FROM pg_index i
                   JOIN pg_class c ON c.oid = i.indexrelid
                   JOIN pg_am am ON am.oid = c.relam
                  WHERE i.indexrelid = to_regclass($1)",
                &[&managed_hnsw_relation(schema)],
            )
            .unwrap()
            .map(|row| (row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)))
    }

    fn manage_hnsw(
        adapter: &PostgresBaselineAdapter,
        mode: SemanticHnswMode,
        model: Option<&str>,
        dimension: Option<usize>,
    ) -> Result<SemanticHnswReport, crate::SearchError> {
        adapter.migrate_storage_with(SemanticHnswOptions {
            mode,
            configured_model: model,
            configured_dimension: dimension,
        })
    }

    fn live_adapter_with_hnsw(prefix: &str) -> (PostgresBaselineAdapter, TestSchemaGuard, String) {
        let (adapter, guard, schema) = live_adapter(prefix);
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("a fresh schema with a documented identity must build the index");
        (adapter, guard, schema)
    }

    /// The SQLSTATE behind either an unwrapped Postgres error or a named admin refusal.
    fn sql_state_of(error: &crate::SearchError) -> Option<String> {
        match error {
            crate::SearchError::Postgres(error) => {
                error.as_db_error().map(|db| db.code().code().to_owned())
            }
            crate::SearchError::ExternalBaseline(message) => message
                .split(|ch: char| ch == ':' || ch.is_whitespace())
                .find(|part| {
                    part.len() == 5
                        && part
                            .get(..2)
                            .is_some_and(|head| head.chars().all(|c| c.is_ascii_digit()))
                })
                .map(str::to_owned),
            _ => None,
        }
    }

    fn insert_snapshot_row(adapter: &PostgresBaselineAdapter, schema: &str, snapshot_id: &str) {
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.snapshots (id, corpus) VALUES ('{snapshot_id}', 'workspace-code')
                 ON CONFLICT (id) DO NOTHING"
            ))
            .unwrap();
    }

    fn insert_serving_rows(
        adapter: &PostgresBaselineAdapter,
        schema: &str,
        snapshot_id: &str,
        model_id: &str,
        dimension: i32,
        rows: usize,
    ) {
        insert_snapshot_row(adapter, schema, snapshot_id);
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT '{snapshot_id}', 'code', '', 'src/F' || g || '.bsl', 0, 'S' || g,
                        'function', 1, 2, '{model_id}', {dimension},
                        ARRAY(SELECT random()::real FROM generate_series(1, {dimension}))::vector
                   FROM generate_series(1, {rows}) AS g;
                 ANALYZE {schema}.serving_semantic"
            ))
            .unwrap();
    }

    fn serving_semantic_rows(adapter: &PostgresBaselineAdapter, schema: &str) -> i64 {
        adapter
            .connect()
            .unwrap()
            .query_one(&format!("SELECT count(*) FROM {schema}.serving_semantic"), &[])
            .unwrap()
            .get(0)
    }

    fn url_with_options(url: &str, options: &str) -> String {
        let separator = if url.contains('?') { '&' } else { '?' };
        let encoded = options.replace(' ', "%20").replace('=', "%3D");
        format!("{url}{separator}options={encoded}")
    }

    fn take_recorded_semantic_search_sql() -> Option<String> {
        super::SEMANTIC_SEARCH_SQL.with(|recorded| recorded.borrow_mut().take())
    }

    #[test]
    fn semantic_hnsw_index_is_named_after_the_schema() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        assert_eq!(adapter.semantic_hnsw_index_name(), "idx_bsl_search_serving_semantic_hnsw");
    }

    /// The lookup name is the one the server stores, not the literal written in the DDL.
    ///
    /// Unquoted identifiers are folded to lower case and cut at 63 bytes; asking the catalog
    /// for the untruncated literal is how `on` ends up building the same index twice.
    #[test]
    fn the_admin_session_gets_the_pool_connect_timeout() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1/bsl",
        ))
        .unwrap();

        let config = adapter.admin_pg_config().unwrap();

        assert_eq!(
            config.get_connect_timeout(),
            Some(&Duration::from_millis(50)),
            "a blackholed admin host must fail in bounded time, as a pooled caller does"
        );
    }

    #[test]
    fn semantic_hnsw_index_name_matches_what_the_server_stores() {
        let name_for = |schema: &str| {
            PostgresBaselineAdapter::new(
                ExternalBaselineConfig::postgres("postgres://example").with_schema(schema),
            )
            .unwrap()
            .semantic_hnsw_index_name()
        };

        assert_eq!(name_for("BSL_Search"), "idx_bsl_search_serving_semantic_hnsw");

        let long = name_for(&"a".repeat(38));
        assert_eq!(long.len(), POSTGRES_IDENTIFIER_LIMIT, "{long}");
        assert_eq!(long, format!("idx_{}_serving_semantic_hns", "a".repeat(38)));
    }

    #[test]
    fn semantic_hnsw_ddl_has_a_literal_dimension_and_a_partial_predicate() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        let ddl = adapter.semantic_hnsw_ddl(1024);

        assert!(
            ddl.contains(
                "CREATE INDEX CONCURRENTLY idx_bsl_search_serving_semantic_hnsw \
                 ON bsl_search.serving_semantic USING hnsw \
                 ((embedding::vector(1024)) vector_cosine_ops) WHERE dimension = 1024"
            ),
            "{ddl}"
        );
        assert!(!ddl.contains('$'), "the dimension must be a literal, not a bind parameter: {ddl}");
    }

    #[test]
    fn embedding_identity_pair_is_parsed_strictly() {
        let metadata = |model: Option<&str>, dimension: Option<&str>| MetadataIdentity {
            model: model.map(str::to_owned),
            dimension: dimension.map(str::to_owned),
        };
        let resolve =
            |metadata: MetadataIdentity, model: Option<&str>, dimension: Option<usize>| {
                super::resolve_admin_identity(metadata, model, dimension)
            };

        assert_eq!(
            resolve(MetadataIdentity::default(), None, None).unwrap(),
            AdminIdentity::Absent,
            "no identity anywhere is absent, not an error"
        );
        assert_eq!(
            resolve(MetadataIdentity::default(), Some("model"), None).unwrap(),
            AdminIdentity::Absent,
            "half of a documented pair is not extended by guessing"
        );
        assert_eq!(
            resolve(metadata(Some("model"), Some("1024")), Some("model"), Some(1024)).unwrap(),
            AdminIdentity::Known { dimension: 1024 }
        );

        let refusal =
            |metadata: MetadataIdentity, model: Option<&str>, dimension: Option<usize>| {
                resolve(metadata, model, dimension).unwrap_err().reason_code()
            };
        assert_eq!(
            refusal(metadata(Some("model"), Some("1024")), Some("other"), Some(1024)),
            Some("semantic_hnsw_identity_mismatch")
        );
        assert_eq!(
            refusal(metadata(Some("model"), Some("1024")), Some("model"), Some(8)),
            Some("semantic_hnsw_identity_mismatch")
        );
        assert_eq!(
            refusal(metadata(Some("model"), None), None, None),
            Some("embedding_identity_incomplete"),
            "half a pair must be named as incomplete"
        );
        assert_eq!(
            refusal(metadata(None, Some("1024")), None, None),
            Some("embedding_identity_incomplete")
        );
        assert_eq!(
            refusal(metadata(Some("   "), Some("1024")), None, None),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(metadata(Some("model"), Some("1024.5")), None, None),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(metadata(Some("model"), Some("0")), None, None),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(metadata(Some("model"), Some("-8")), None, None),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(MetadataIdentity::default(), Some(""), Some(8)),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(MetadataIdentity::default(), Some("model"), Some(0)),
            Some("embedding_identity_invalid")
        );
        assert_eq!(
            refusal(MetadataIdentity::default(), Some("model"), Some(i32::MAX as usize + 1)),
            Some("embedding_identity_invalid")
        );
    }

    #[test]
    fn semantic_search_sql_binds_everything_but_the_verified_dimension_and_limit() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        let sql = adapter.semantic_search_sql(128, 10, false);
        assert!(sql.contains("WITH candidates AS MATERIALIZED"), "{sql}");
        assert!(sql.contains("embedding::vector(128) <=> $1::text::vector(128)"), "{sql}");
        assert!(sql.contains("snapshot_id = $2 AND model_id = $3 AND dimension = 128"), "{sql}");
        assert!(sql.contains("LIMIT 10"), "{sql}");
        assert!(sql.contains("1.0 - distance AS score"), "{sql}");
        assert!(sql.contains("ORDER BY distance + 0"), "{sql}");
        assert!(!sql.contains("LIMIT $"), "{sql}");
        assert!(!sql.contains("collection = $"), "no collection filter unless asked: {sql}");

        let with_collection = adapter.semantic_search_sql(128, 25, true);
        assert!(with_collection.contains("AND collection = $4"), "{with_collection}");
        assert!(with_collection.contains("LIMIT 25"), "{with_collection}");
        // Every filter has to narrow the candidate set BEFORE the approximate limit; a filter
        // moved after it would make the CTE return unrelated rows and lean on the exact
        // fallback for every collection query.
        let limit_at = with_collection.find("LIMIT 25").unwrap();
        for filter in ["snapshot_id = $2", "model_id = $3", "dimension = 128", "collection = $4"] {
            let at = with_collection
                .find(filter)
                .unwrap_or_else(|| panic!("{filter}: {with_collection}"));
            assert!(at < limit_at, "{filter} must precede the limit: {with_collection}");
        }
    }

    #[test]
    fn semantic_search_sql_keeps_the_legacy_exact_shape_above_the_hnsw_limit() {
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres("postgres://example").with_schema("bsl_search"),
        )
        .unwrap();

        assert!(super::hnsw_supported_dimension(1));
        assert!(super::hnsw_supported_dimension(SEMANTIC_HNSW_MAX_DIMENSION));
        assert!(!super::hnsw_supported_dimension(SEMANTIC_HNSW_MAX_DIMENSION + 1));
        assert!(!super::hnsw_supported_dimension(0));

        let sql = adapter.semantic_search_exact_sql(false);
        assert!(sql.contains("1.0 - (embedding <=> $1::text::vector) AS score"), "{sql}");
        assert!(sql.contains("dimension = $4"), "{sql}");
        assert!(sql.contains("LIMIT $5"), "{sql}");
        assert!(!sql.contains("MATERIALIZED"), "{sql}");
        assert!(!sql.contains("::vector("), "the legacy exact query casts nothing: {sql}");

        let with_collection = adapter.semantic_search_exact_sql(true);
        assert!(with_collection.contains("collection = $5"), "{with_collection}");
        assert!(with_collection.contains("LIMIT $6"), "{with_collection}");
        let limit_at = with_collection.find("LIMIT $6").unwrap();
        for filter in ["snapshot_id = $2", "model_id = $3", "dimension = $4", "collection = $5"] {
            let at = with_collection
                .find(filter)
                .unwrap_or_else(|| panic!("{filter}: {with_collection}"));
            assert!(at < limit_at, "{filter} must precede the limit: {with_collection}");
        }
    }

    #[test]
    fn semantic_search_rejects_a_wrong_query_vector_length() {
        let adapter = PostgresBaselineAdapter::new(ExternalBaselineConfig::postgres(
            "postgres://127.0.0.1:1",
        ))
        .unwrap();

        let mismatch = adapter
            .semantic_search_baseline("s", &[0.1, 0.2, 0.3], "model", 4, None, 10)
            .unwrap_err();
        assert_eq!(
            mismatch.reason_code(),
            Some("semantic_search_embedding_dimension_mismatch"),
            "{mismatch}"
        );

        let invalid =
            adapter.semantic_search_baseline("s", &[0.1], "model", 0, None, 10).unwrap_err();
        assert_eq!(invalid.reason_code(), Some("semantic_search_invalid_dimension"), "{invalid}");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn migrating_with_semantic_hnsw_builds_a_valid_partial_index() {
        let (adapter, _guard, schema) = live_adapter("hnswbuild");

        let report = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        match report.outcome {
            SemanticHnswOutcome::IndexReady { index, dimension, .. } => {
                assert_eq!(index, format!("idx_{schema}_serving_semantic_hnsw"));
                assert_eq!(dimension, 4);
            }
            other => panic!("a known identity must build the index: {other:?}"),
        }
        assert!(report.maintenance_work_mem.is_some(), "the GUC is reported, not changed");
        assert!(report.max_parallel_maintenance_workers.is_some());

        let (am, valid, ready, expression, predicate) =
            hnsw_index_definition(&adapter, &schema).expect("the managed index must exist");
        assert_eq!(am, "hnsw");
        assert!(valid, "the built index must be valid");
        assert!(ready, "the built index must be ready");
        assert!(expression.contains("vector(4)"), "{expression}");
        assert!(predicate.replace(' ', "").contains("dimension=4"), "{predicate}");
    }

    /// A schema long enough for the managed name to be cut still addresses the same object.
    ///
    /// 38 bytes: `idx_<schema>_serving_semantic_hnsw` is 64 bytes and the server stores 63, while
    /// no two declared names collide at this length (the collision guard stays quiet). A lookup
    /// by the untruncated literal would miss the index the very same `on` just created.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_truncated_managed_index_name_is_still_addressable() {
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let schema: String =
            format!("{:_<38}", unique_schema("hnswtrunc")).chars().take(38).collect();
        let adapter = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url).with_schema(&schema),
        )
        .unwrap();
        let _schema_guard = TestSchemaGuard { adapter: adapter.clone(), schema: schema.clone() };
        adapter.migrate_storage().unwrap();

        let first = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("the truncated name must be found after the build");
        assert!(matches!(first.outcome, SemanticHnswOutcome::IndexReady { .. }));
        let stored_name = adapter.semantic_hnsw_index_name();
        assert_eq!(stored_name.len(), POSTGRES_IDENTIFIER_LIMIT, "the catalog stores 63 bytes");
        let relation = format!("{schema}.{stored_name}");
        assert!(relation_oid(&adapter, &relation) > 0, "the index must be in the catalog");
        let oid = relation_oid(&adapter, &relation);

        let second = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("a repeated on must find the same index, not create it again");
        assert!(matches!(second.outcome, SemanticHnswOutcome::IndexReady { .. }));
        assert_eq!(relation_oid(&adapter, &relation), oid, "the index must not be rebuilt");

        let off = manage_hnsw(&adapter, SemanticHnswMode::Off, None, None).unwrap();
        assert_eq!(
            off.outcome,
            SemanticHnswOutcome::Off { dropped: true, index: stored_name.clone() },
            "the report names the object the server actually stores"
        );
        assert!(!relation_exists(&adapter, &relation));
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn a_second_admin_migrate_keeps_the_index_oid() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswnoopnoop");
        let relation = managed_hnsw_relation(&schema);
        let before = relation_oid(&adapter, &relation);

        let report = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        assert!(matches!(report.outcome, SemanticHnswOutcome::IndexReady { .. }));
        assert_eq!(
            relation_oid(&adapter, &relation),
            before,
            "a matching index must not be rebuilt on a repeated migration"
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_rebuilds_a_wrong_or_invalid_semantic_index() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswrepair");
        let relation = managed_hnsw_relation(&schema);
        let valid_before = relation_oid(&adapter, &relation);

        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "DROP INDEX {relation};
                 CREATE INDEX idx_{schema}_serving_semantic_hnsw
                     ON {schema}.serving_semantic (dimension)"
            ))
            .unwrap();
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("a wrong definition under the managed name is repaired");
        let (am, valid, ready, ..) =
            hnsw_index_definition(&adapter, &schema).expect("the index must exist");
        assert_eq!(am, "hnsw", "the wrong index must have been replaced");
        assert!(valid && ready);
        assert_ne!(relation_oid(&adapter, &relation), valid_before);

        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "UPDATE pg_index SET indisvalid = false WHERE indexrelid = to_regclass('{relation}')"
            ))
            .expect("the live test role must be able to mark the catalog entry invalid");
        assert!(
            !hnsw_index_definition(&adapter, &schema).unwrap().1,
            "control: the index must be invalid before the repair"
        );
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("invalid residue is rebuilt");
        let (_, valid, ready, ..) =
            hnsw_index_definition(&adapter, &schema).expect("the rebuilt index must exist");
        assert!(valid && ready, "the rebuilt index must be valid and ready");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_off_drops_only_the_managed_semantic_index_and_keeps_rows() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswdropped");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        embed_all(&adapter, &[&document]);
        publish_plain(
            &adapter,
            Snapshot::new("off", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        adapter.populate_serving_semantic("off", "model", 4).unwrap();
        let rows_before = serving_semantic_rows(&adapter, &schema);
        assert!(rows_before > 0, "control: there must be rows to preserve");
        let btree = format!("{schema}.idx_{schema}_serving_semantic_snapshot_model");
        assert!(relation_exists(&adapter, &btree));

        let report = manage_hnsw(&adapter, SemanticHnswMode::Off, None, None).unwrap();

        assert_eq!(
            report.outcome,
            SemanticHnswOutcome::Off { dropped: true, index: adapter.semantic_hnsw_index_name() }
        );
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));
        assert!(relation_exists(&adapter, &btree), "the snapshot/model btree must survive");
        assert_eq!(serving_semantic_rows(&adapter, &schema), rows_before);
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT),
            "off is an accelerator rollback, not a version downgrade"
        );

        let again = manage_hnsw(&adapter, SemanticHnswMode::Off, None, None).unwrap();
        assert!(matches!(again.outcome, SemanticHnswOutcome::Off { dropped: false, .. }));
    }

    fn take_the_managed_name_with_a_foreign_index(adapter: &PostgresBaselineAdapter, schema: &str) {
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "CREATE INDEX idx_{schema}_serving_semantic_hnsw ON {schema}.snapshots (id)"
            ))
            .unwrap();
    }

    fn assert_the_foreign_index_survives(adapter: &PostgresBaselineAdapter, schema: &str) {
        let owner: String = adapter
            .connect()
            .unwrap()
            .query_one(
                "SELECT c.relname::TEXT
                   FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
                  WHERE i.indexrelid = to_regclass($1) AND i.indrelid = to_regclass($2)",
                &[&managed_hnsw_relation(schema), &format!("{schema}.snapshots")],
            )
            .unwrap()
            .get(0);
        assert!(!owner.is_empty(), "the foreign object under the managed name must not be dropped");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_refuses_a_foreign_object_with_the_managed_name() {
        let (adapter, _guard, schema) = live_adapter("hnswforeign");
        take_the_managed_name_with_a_foreign_index(&adapter, &schema);

        let error =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap_err();

        assert_eq!(error.reason_code(), Some("semantic_hnsw_index_conflict"), "{error}");
        assert_the_foreign_index_survives(&adapter, &schema);
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_off_refuses_a_foreign_object_with_the_managed_name() {
        let (adapter, _guard, schema) = live_adapter("hnswforeignoff");
        take_the_managed_name_with_a_foreign_index(&adapter, &schema);
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        publish_plain(
            &adapter,
            Snapshot::new("keep", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );

        let error = manage_hnsw(&adapter, SemanticHnswMode::Off, None, None).unwrap_err();

        assert_eq!(error.reason_code(), Some("semantic_hnsw_index_conflict"), "{error}");
        assert_the_foreign_index_survives(&adapter, &schema);
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT)
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_stops_at_lock_timeout_and_leaves_the_holder_running() {
        let (adapter, _guard, schema) = live_adapter("hnswlock");
        let mut holder = adapter.admin_client().unwrap();
        holder
            .batch_execute(&format!(
                "BEGIN;
                 LOCK TABLE {schema}.serving_semantic IN ACCESS EXCLUSIVE MODE"
            ))
            .unwrap();

        let error =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap_err();

        assert_eq!(
            sql_state_of(&error).as_deref(),
            Some("55P03"),
            "the bounded wait must surface as a lock timeout, not as a silent skip: {error}"
        );
        let alive: i32 = holder.query_one("SELECT 1", &[]).unwrap().get(0);
        assert_eq!(alive, 1, "the holder must not be cancelled");
        holder.batch_execute("ROLLBACK").unwrap();

        let report = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("the retry after the holder releases succeeds");
        assert!(matches!(report.outcome, SemanticHnswOutcome::IndexReady { .. }));
    }

    /// The claimed model is the trimmed one the resolver compared, so publishing still matches.
    ///
    /// Recording the raw config would store `"  model  "` and the publisher's exact comparison
    /// would then refuse the very model `admin migrate` just accepted.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_claims_the_configured_model_without_surrounding_spaces() {
        let (adapter, _guard, _schema) = live_adapter("hnswtrim");

        let report =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("  model  "), Some(4)).unwrap();

        assert!(matches!(report.outcome, SemanticHnswOutcome::IndexReady { .. }));
        assert_eq!(
            adapter.read_embedding_identity().unwrap(),
            Some(("model".to_owned(), 4)),
            "the recorded identity must be the trimmed model"
        );
        adapter
            .ensure_embedding_identity("model", 4)
            .expect("the publisher's exact identity comparison must accept the same model");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_refuses_a_conflicting_embedding_identity() {
        let (adapter, _guard, _schema) = live_adapter_with_hnsw("hnswident");
        let before = adapter.read_embedding_identity().unwrap();

        let other_model =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("other-model"), Some(4)).unwrap_err();
        assert_eq!(
            other_model.reason_code(),
            Some("semantic_hnsw_identity_mismatch"),
            "{other_model}"
        );
        let other_dimension =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(8)).unwrap_err();
        assert_eq!(
            other_dimension.reason_code(),
            Some("semantic_hnsw_identity_mismatch"),
            "{other_dimension}"
        );

        assert_eq!(adapter.read_embedding_identity().unwrap(), before, "identity must not move");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_off_ignores_a_conflicting_identity() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswidentoff");
        let before = adapter.read_embedding_identity().unwrap();

        let report =
            manage_hnsw(&adapter, SemanticHnswMode::Off, Some("other-model"), Some(8)).unwrap();

        assert_eq!(
            report.outcome,
            SemanticHnswOutcome::Off { dropped: true, index: adapter.semantic_hnsw_index_name() }
        );
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));
        assert_eq!(
            adapter.read_embedding_identity().unwrap(),
            before,
            "the rollback must not depend on, or change, the identity"
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_reports_exact_only_without_identity() {
        let (adapter, _guard, schema) = live_adapter("hnswnoidentity");

        let report = manage_hnsw(&adapter, SemanticHnswMode::On, None, None).unwrap();
        assert_eq!(report.outcome, SemanticHnswOutcome::ExactOnlyNoIdentity);
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));

        let partial = manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), None).unwrap();
        assert_eq!(partial.outcome, SemanticHnswOutcome::ExactOnlyNoIdentity);
        assert_eq!(adapter.read_embedding_identity().unwrap(), None, "half a pair is not claimed");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_refuses_rows_whose_vector_dims_differ_from_their_dimension() {
        let (adapter, _guard, schema) = live_adapter("hnswbaddims");
        insert_snapshot_row(&adapter, &schema, "bad");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, path, ordinal, symbol_name, kind, line_start,
                     line_end, model_id, dimension, embedding)
                 VALUES ('bad', 'code', 'src/A.bsl', 0, 'A', 'function', 1, 2, 'model', 4,
                         '[1,0,0]'::vector)"
            ))
            .unwrap();

        let error =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap_err();

        assert_eq!(error.reason_code(), Some("semantic_hnsw_data_mismatch"), "{error}");
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));
        assert_eq!(serving_semantic_rows(&adapter, &schema), 1, "the offending row is untouched");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_leaves_exact_search_for_a_dimension_above_the_hnsw_limit() {
        let (adapter, _guard, schema) = live_adapter("hnswbigdim");
        let dimension = (SEMANTIC_HNSW_MAX_DIMENSION + 1) as usize;

        let report =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(dimension)).unwrap();

        assert_eq!(
            report.outcome,
            SemanticHnswOutcome::ExactOnlyDimension { dimension: dimension as i32 }
        );
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));
        assert!(!super::hnsw_supported_dimension(dimension as i32));
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT)
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_uses_the_hnsw_index_without_forcing_the_planner() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswplan");
        insert_serving_rows(&adapter, &schema, "plan", "model", 4, 12_000);

        let vector_text = "[0.1,0.2,0.3,0.4]".to_owned();
        let snapshot_id = "plan".to_owned();
        let model_id = "model".to_owned();
        let params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            vec![&vector_text, &snapshot_id, &model_id];
        let sql = format!("EXPLAIN (COSTS OFF) {}", adapter.semantic_search_sql(4, 10, false));
        let plan = adapter
            .connect()
            .unwrap()
            .query(&sql, &params)
            .unwrap()
            .into_iter()
            .map(|row| row.get::<_, String>(0))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(plan.contains("Index Scan"), "the planner must reach the index: {plan}");
        assert!(plan.to_ascii_lowercase().contains("hnsw"), "{plan}");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_falls_back_to_the_full_exact_result_below_k() {
        let (adapter, _guard, schema) = live_adapter("hnswfallback");
        // 1% of the table is the target snapshot, so an unforced plan really uses HNSW. Its
        // graph walk is bounded by `hnsw.max_scan_tuples`: the three reachable rows of the
        // snapshot are far from the query and the rest are zero vectors, which cosine HNSW does
        // not index — so a tiny budget cannot fill `K`.
        insert_snapshot_row(&adapter, &schema, "other");
        insert_snapshot_row(&adapter, &schema, "fallback");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'other', 'code', '', 'src/O' || g || '.bsl', 0, 'O' || g, 'function',
                        1, 2, 'model', 4,
                        ARRAY[0.1 + g * 1e-7, 0.2, 0.3, 0.4]::vector
                   FROM generate_series(1, 100000) AS g;
                 INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'fallback', 'code', '', 'src/F' || g || '.bsl', 0, 'F' || g, 'function',
                        1, 2, 'model', 4,
                        ARRAY[-1.0 + g * 1e-6, -0.9, -0.8, -0.7]::vector
                   FROM generate_series(1, 3) AS g;
                 INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'fallback', 'code', '', 'src/Z' || g || '.bsl', 0, 'Z' || g, 'function',
                        1, 2, 'model', 4, '[0,0,0,0]'::vector
                   FROM generate_series(1, 997) AS g;
                 ANALYZE {schema}.serving_semantic"
            ))
            .unwrap();
        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4))
            .expect("the index is built over the fixture");

        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        // A role-level setting would not reach this session: the `role` GUC supplied at startup
        // does not apply that role's per-role settings (verified), so the GUC goes in directly.
        let budgeted = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url_with_options(&url, "-c hnsw.max_scan_tuples=1"))
                .with_schema(&schema),
        )
        .unwrap();

        let embedding = [0.1f32, 0.2, 0.3, 0.4];
        let vector_text = "[0.1,0.2,0.3,0.4]".to_owned();
        let snapshot_id = "fallback".to_owned();
        let model_id = "model".to_owned();
        let params: Vec<&(dyn postgres::types::ToSql + Sync)> =
            vec![&vector_text, &snapshot_id, &model_id];
        let mut control = budgeted.connect().unwrap();
        control
            .batch_execute("SET hnsw.ef_search = 100; SET hnsw.iterative_scan = relaxed_order")
            .unwrap();
        let candidates =
            control.query(&adapter.semantic_search_sql(4, 10, false), &params).unwrap();
        // The library registers its GUCs lazily, so the value can only be read after a query
        // that used them — which makes this the control that the tiny budget is really active.
        let budget: String = control.query_one("SHOW hnsw.max_scan_tuples", &[]).unwrap().get(0);
        assert_eq!(budget, "1", "control: the session must carry the tiny scan budget");
        assert!(
            candidates.len() < 10,
            "control: the tiny scan budget must underfill, got {}",
            candidates.len()
        );

        let hits = budgeted
            .semantic_search_baseline("fallback", &embedding, "model", 4, None, 10)
            .unwrap();

        assert_eq!(
            hits.len(),
            10,
            "the adapter must return the whole exact result, not the ANN subset"
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_keeps_other_dimensions_out_and_refuses_a_wrong_vector_length() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswdims");
        insert_snapshot_row(&adapter, &schema, "dims");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, path, ordinal, symbol_name, kind, line_start,
                     line_end, model_id, dimension, embedding)
                 VALUES ('dims', 'code', 'src/A.bsl', 0, 'A', 'function', 1, 2, 'model', 4,
                         '[1,0,0,0]'::vector),
                        ('dims', 'code', 'src/B.bsl', 0, 'B', 'function', 1, 2, 'model', 3,
                         '[1,0,0]'::vector)"
            ))
            .unwrap();

        let hits = adapter
            .semantic_search_baseline("dims", &[1.0, 0.0, 0.0, 0.0], "model", 4, None, 10)
            .unwrap();
        let paths: Vec<&str> = hits.iter().map(|hit| hit.path.as_str()).collect();
        assert_eq!(paths, ["src/A.bsl"], "a row of another dimension must never be a hit");

        let error = adapter
            .semantic_search_baseline("dims", &[1.0, 0.0, 0.0], "model", 4, None, 10)
            .unwrap_err();
        assert_eq!(
            error.reason_code(),
            Some("semantic_search_embedding_dimension_mismatch"),
            "{error}"
        );
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_executes_the_ann_sql_when_the_index_exists() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswseam");
        insert_serving_rows(&adapter, &schema, "seam", "model", 4, 40);
        let _ = take_recorded_semantic_search_sql();

        let hits = adapter
            .semantic_search_baseline("seam", &[0.1, 0.2, 0.3, 0.4], "model", 4, None, 10)
            .unwrap();

        assert_eq!(hits.len(), 10);
        let sql = take_recorded_semantic_search_sql().expect("the search must send SQL");
        assert!(sql.contains("WITH candidates AS MATERIALIZED"), "{sql}");
        assert!(sql.contains("embedding::vector(4)"), "{sql}");
        assert!(sql.contains("ORDER BY distance + 0"), "{sql}");
        assert!(sql.contains("LIMIT 10"), "the limit must be a literal: {sql}");
        assert!(!sql.contains("LIMIT $"), "{sql}");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_returns_the_same_scores_and_spans_with_and_without_the_index() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswparity");
        insert_snapshot_row(&adapter, &schema, "parity");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'parity', 'code', '', 'src/F' || g || '.bsl', 0, 'S' || g, 'function',
                        g, g + 3, 'model', 4,
                        ARRAY[(g % 5)::real * 0.2, (g % 3)::real * 0.3, 0.5,
                              (g % 7)::real * 0.1]::vector
                   FROM generate_series(1, 20) AS g;
                 ANALYZE {schema}.serving_semantic"
            ))
            .unwrap();

        let summary = |hits: &[crate::SemanticHit]| {
            let mut rows: Vec<_> = hits
                .iter()
                .map(|hit| {
                    (
                        hit.path.clone(),
                        hit.symbol_name.clone(),
                        hit.line_start,
                        hit.line_end,
                        hit.source_span.clone(),
                        hit.score,
                    )
                })
                .collect();
            rows.sort_by(|left, right| left.0.cmp(&right.0));
            rows
        };

        let with_index = adapter
            .semantic_search_baseline("parity", &[0.1, 0.2, 0.3, 0.4], "model", 4, None, 10)
            .unwrap();
        assert_eq!(with_index.len(), 10);
        let before = summary(&with_index);

        // The search above takes the ANN statement even without an index (the choice is by
        // dimension, not by catalog), so "off" alone compares that statement with itself. The
        // exact statement is executed directly here: this is the scan the score has to match.
        let exact = {
            let vector_text = "[0.1,0.2,0.3,0.4]".to_owned();
            let snapshot_id = "parity".to_owned();
            let model_id = "model".to_owned();
            let dimension = 4i32;
            let limit = 10i64;
            let sql = adapter.semantic_search_exact_sql(false);
            let rows = adapter
                .connect()
                .unwrap()
                .query(&sql, &[&vector_text, &snapshot_id, &model_id, &dimension, &limit])
                .unwrap();
            let mut rows: Vec<_> = rows
                .iter()
                .map(|row| {
                    (
                        row.get::<_, String>("path"),
                        row.get::<_, String>("symbol_name"),
                        row.get::<_, i32>("line_start") as u32,
                        row.get::<_, i32>("line_end") as u32,
                        None::<crate::SourceSpan>,
                        row.get::<_, f64>("score") as f32,
                    )
                })
                .collect();
            rows.sort_by(|left, right| left.0.cmp(&right.0));
            rows
        };
        assert_eq!(
            exact, before,
            "score and spans must match the exact scan, not just a second ANN run"
        );

        manage_hnsw(&adapter, SemanticHnswMode::Off, None, None).unwrap();
        let without_index = adapter
            .semantic_search_baseline("parity", &[0.1, 0.2, 0.3, 0.4], "model", 4, None, 10)
            .unwrap();

        assert_eq!(summary(&without_index), before, "score and spans must not depend on the index");
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_settings_do_not_leak_into_the_next_pooled_request() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswguc");
        insert_serving_rows(&adapter, &schema, "guc", "model", 4, 40);

        adapter
            .semantic_search_baseline("guc", &[0.1, 0.2, 0.3, 0.4], "model", 4, None, 10)
            .unwrap();

        let mut client = adapter.connect().unwrap();
        let ef_search: String = client.query_one("SHOW hnsw.ef_search", &[]).unwrap().get(0);
        let iterative: String = client.query_one("SHOW hnsw.iterative_scan", &[]).unwrap().get(0);
        assert_eq!(ef_search, "40", "the search's SET LOCAL must not survive its transaction");
        assert_eq!(iterative, "off", "the search's SET LOCAL must not survive its transaction");
    }

    /// Publishes under a role that cannot run DDL, proving the write path stays DML-only.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn publishing_stays_dml_only_under_a_role_without_ddl() {
        let (adapter, _guard, schema) = live_adapter("dmlonlyrole");
        let role = unique_schema("dmlonly");
        let mut admin = adapter.admin_client().unwrap();
        admin
            .batch_execute(&format!(
                "CREATE ROLE {role} NOLOGIN;
                 GRANT USAGE ON SCHEMA {schema} TO {role};
                 GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {schema} TO {role}"
            ))
            .unwrap();
        let url = std::env::var("BSL_TEST_PG_URL")
            .expect("BSL_TEST_PG_URL must point to a live Postgres to run this test");
        let writer = PostgresBaselineAdapter::new(
            ExternalBaselineConfig::postgres(url_with_options(&url, &format!("-c role={role}")))
                .with_schema(&schema),
        )
        .unwrap();

        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        writer
            .publish_snapshot(
                &Snapshot::new("dml", CorpusId::WorkspaceCode),
                &SnapshotPublishMetadata::default(),
                std::slice::from_ref(&document),
            )
            .expect("publishing must not need DDL rights");

        let error = manage_hnsw(&writer, SemanticHnswMode::On, Some("model"), Some(4)).unwrap_err();
        assert_eq!(
            sql_state_of(&error).as_deref(),
            Some("42501"),
            "control: the role really cannot run the admin DDL: {error}"
        );

        admin.batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE IF EXISTS {role}")).unwrap();
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn publishing_does_not_create_the_hnsw_index() {
        let (adapter, _guard, schema) = live_adapter("publishernoann");
        let document = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        embed_all(&adapter, &[&document]);
        publish_plain(
            &adapter,
            Snapshot::new("pub", CorpusId::WorkspaceCode),
            std::slice::from_ref(&document),
        );
        adapter.populate_serving_semantic("pub", "model", 4).unwrap();

        assert!(
            !relation_exists(&adapter, &managed_hnsw_relation(&schema)),
            "the writer must not create an index, not even when it occupies the identity first"
        );

        adapter.ensure_embedding_identity("model", 4).unwrap();
        let report = manage_hnsw(&adapter, SemanticHnswMode::On, None, None).unwrap();
        assert!(matches!(report.outcome, SemanticHnswOutcome::IndexReady { .. }));
    }

    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn publishing_indexes_new_rows_through_the_partial_hnsw() {
        let (adapter, _guard, _schema) = live_adapter_with_hnsw("publisherhnsw");
        let a = indexed_document("code", "src/A.bsl", "A", 1, "hash-a", "text-a");
        let b = indexed_document("code", "src/B.bsl", "B", 1, "hash-b", "text-b");
        embed_all(&adapter, &[&a, &b]);

        publish_plain(
            &adapter,
            Snapshot::new("p1", CorpusId::WorkspaceCode),
            std::slice::from_ref(&a),
        );
        adapter.populate_serving_semantic("p1", "model", 4).unwrap();
        let first = adapter
            .semantic_search_baseline("p1", &[1.0, 0.0, 0.5, 0.0], "model", 4, None, 10)
            .unwrap();
        assert_eq!(first[0].path, "src/A.bsl", "the published row must be its own nearest hit");

        publish_plain(
            &adapter,
            Snapshot::new("p2", CorpusId::WorkspaceCode).with_parent("p1"),
            std::slice::from_ref(&b),
        );
        adapter.populate_serving_semantic("p2", "model", 4).unwrap();

        let second = adapter
            .semantic_search_baseline("p2", &[1.0, 1.0, 0.5, -1.0], "model", 4, None, 10)
            .unwrap();
        assert_eq!(second[0].path, "src/B.bsl", "the new row must be indexed without a rebuild");
        let gone = adapter
            .semantic_search_baseline("p2", &[1.0, 0.0, 0.5, 0.0], "model", 4, None, 10)
            .unwrap();
        assert_eq!(
            gone.iter().map(|hit| hit.path.as_str()).collect::<Vec<_>>(),
            ["src/B.bsl"],
            "the row the child no longer carries must not be visible through the index"
        );
    }

    /// A collection filter narrows the ANN candidate set itself, not the result after `LIMIT`.
    ///
    /// The nearer rows belong to another collection: had the filter been applied outside the
    /// CTE, the approximate top-10 would have held only those rows, the filtered list would
    /// underfill, and the exact fallback would answer instead. The recorded SQL is therefore
    /// part of the assertion, not just the returned rows.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_filters_by_collection_before_the_ann_limit() {
        let (adapter, _guard, schema) = live_adapter_with_hnsw("hnswcollection");
        insert_snapshot_row(&adapter, &schema, "coll");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'coll', 'code', '', 'src/C' || g || '.bsl', 0, 'C' || g, 'function',
                        1, 2, 'model', 4, '[1,0,0,0]'::vector
                   FROM generate_series(1, 40) AS g;
                 INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 SELECT 'coll', 'other', '', 'src/O' || g || '.bsl', 0, 'O' || g, 'function',
                        1, 2, 'model', 4, '[0.1,0.2,0.3,0.4]'::vector
                   FROM generate_series(1, 40) AS g;
                 ANALYZE {schema}.serving_semantic"
            ))
            .unwrap();
        let _ = take_recorded_semantic_search_sql();

        let hits = adapter
            .semantic_search_baseline("coll", &[0.1, 0.2, 0.3, 0.4], "model", 4, Some("code"), 10)
            .unwrap();

        assert_eq!(hits.len(), 10);
        assert!(hits.iter().all(|hit| hit.collection == "code"), "{hits:?}");
        let sql = take_recorded_semantic_search_sql().expect("the search must send SQL");
        assert!(
            sql.contains("WITH candidates AS MATERIALIZED"),
            "the fallback must not answer: {sql}"
        );
        let filter_at = sql.find("collection = $4").expect("the collection must be bound: {sql}");
        let limit_at = sql.find("LIMIT 10").expect("{sql}");
        assert!(filter_at < limit_at, "the filter must precede the ANN limit: {sql}");
    }

    /// Above pgvector's HNSW limit the adapter sends the pre-existing exact statement.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn semantic_search_uses_the_legacy_exact_query_above_the_hnsw_limit() {
        let (adapter, _guard, schema) = live_adapter("hnswoverlimit");
        let dimension = SEMANTIC_HNSW_MAX_DIMENSION + 1;
        insert_snapshot_row(&adapter, &schema, "over");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "INSERT INTO {schema}.serving_semantic
                    (snapshot_id, collection, root_id, path, ordinal, symbol_name, kind,
                     line_start, line_end, model_id, dimension, embedding)
                 VALUES ('over', 'code', '', 'src/Big.bsl', 0, 'Big', 'function', 1, 2,
                         'model', {dimension},
                         ARRAY(SELECT 0.25::real FROM generate_series(1, {dimension}))::vector);
                 ANALYZE {schema}.serving_semantic"
            ))
            .unwrap();
        let _ = take_recorded_semantic_search_sql();

        let hits = adapter
            .semantic_search_baseline(
                "over",
                &vec![0.25f32; dimension as usize],
                "model",
                dimension as usize,
                None,
                10,
            )
            .unwrap();

        assert_eq!(hits.len(), 1);
        let sql = take_recorded_semantic_search_sql().expect("the search must send SQL");
        assert!(!sql.contains("MATERIALIZED"), "{sql}");
        assert!(!sql.contains("::vector("), "the legacy exact query casts nothing: {sql}");
        assert!(sql.contains("dimension = $4"), "{sql}");
        assert!(sql.contains("LIMIT $5"), "{sql}");
    }

    /// The admin session releases its advisory lock and leaves no GUC in the pool.
    ///
    /// `CREATE INDEX CONCURRENTLY` needs a session lock rather than a transaction one, so a
    /// leaked client would keep every later migration waiting. Acquiring the same key from a
    /// fresh session after the command proves the lock is gone; a pooled connection proves the
    /// session-scoped `lock_timeout` stayed on the admin session.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_releases_its_session_lock_and_settings() {
        let (adapter, _guard, schema) = live_adapter("hnswunlock");
        let pool_lock_timeout: String =
            adapter.connect().unwrap().query_one("SHOW lock_timeout", &[]).unwrap().get(0);

        manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap();

        let mut probe = adapter.admin_client().unwrap();
        let acquired: bool = probe
            .query_one("SELECT pg_try_advisory_lock(hashtext($1))", &[&schema])
            .unwrap()
            .get(0);
        assert!(acquired, "the admin session lock must be released when its client closes");
        probe.execute("SELECT pg_advisory_unlock(hashtext($1))", &[&schema]).unwrap();

        let after: String =
            adapter.connect().unwrap().query_one("SHOW lock_timeout", &[]).unwrap().get(0);
        assert_eq!(
            after, pool_lock_timeout,
            "the admin's session-scoped lock_timeout must not reach a pooled connection"
        );
    }

    /// A failed `CREATE INDEX` is an admin failure that names its phase and SQLSTATE.
    ///
    /// A partitioned table deterministically refuses `CONCURRENTLY` with `0A000`, so the test
    /// reaches the real build statement without a lock race or a fault-injection hook. The
    /// partitioned shape is a fixture for that refusal, not a proposed storage layout.
    #[test]
    #[ignore = "requires a live Postgres; set BSL_TEST_PG_URL and run with --ignored"]
    fn admin_migrate_reports_a_failed_ann_build_with_its_phase() {
        let (adapter, _guard, schema) = live_adapter("hnswannfail");
        adapter
            .connect()
            .unwrap()
            .batch_execute(&format!(
                "DROP TABLE {schema}.serving_semantic;
                 CREATE TABLE {schema}.serving_semantic (
                    snapshot_id TEXT NOT NULL,
                    collection TEXT NOT NULL,
                    root_id TEXT NOT NULL DEFAULT '',
                    path TEXT NOT NULL,
                    ordinal INTEGER NOT NULL,
                    model_id TEXT NOT NULL,
                    dimension INTEGER NOT NULL,
                    embedding vector NOT NULL,
                    PRIMARY KEY (snapshot_id, model_id, collection, root_id, path, ordinal)
                 ) PARTITION BY LIST (collection);
                 CREATE TABLE {schema}.serving_semantic_default
                    PARTITION OF {schema}.serving_semantic DEFAULT"
            ))
            .unwrap();

        let error =
            manage_hnsw(&adapter, SemanticHnswMode::On, Some("model"), Some(4)).unwrap_err();

        let message = error.to_string();
        assert!(message.contains("semantic_hnsw_build_failed"), "{message}");
        assert!(message.contains("create index"), "the failure must name its phase: {message}");
        assert!(message.contains("0A000"), "the failure must carry the SQLSTATE: {message}");
        assert!(!relation_exists(&adapter, &managed_hnsw_relation(&schema)));
        assert_eq!(
            adapter.get_schema_version().unwrap(),
            Some(crate::error::SCHEMA_VERSION_CURRENT),
            "the structural migration before the failed build is kept"
        );
    }
}
