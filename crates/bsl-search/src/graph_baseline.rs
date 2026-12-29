//! Centralized PostgreSQL Graph Baseline storage, migrations, bulk COPY publisher,
//! and batched server-side SQL query adapter (card #252).
//!
//! Shares the same PostgreSQL 18 database (`bsl_search`), per-project `schema`,
//! `_schema_metadata_` table, `credential_helper` (`bsl-analyzer.postgres-helper.v1`),
//! and `root_id` portability rules as `central-postgres-search`.

mod completeness;
mod retention;

use crate::error::SearchError;
use crate::external_baseline::ensure_root_ids_portable;
use postgres::{GenericClient, NoTls, Row};
use r2d2_postgres::{r2d2::Pool, PostgresConnectionManager};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::time::Duration;
use stdx::case::CaseExt;

pub const GRAPH_PG_SCHEMA_VERSION: u32 = 2;
const SCHEMA_METADATA_TABLE: &str = "_schema_metadata_";
const GRAPH_SCHEMA_VERSION_SETTING: &str = "graph_schema_version";
const DEFAULT_POOL_MAX: u32 = 2;
const DEFAULT_RESOLVE_CANDIDATE_CAP: i64 = 4_000;

pub type ModuleFirstMember = (Option<String>, Option<String>, Option<String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphSnapshotRecord {
    pub snapshot_id: String,
    pub schema_version: u32,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub parent_snapshot_id: Option<String>,
    pub fingerprint: u64,
    pub topology_fp: u64,
    pub platform_help_fp: u64,
    pub file_count: usize,
    pub node_count: usize,
    pub edge_count: usize,
    pub casing_variants: Vec<String>,
    pub unread_paths_json: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphHeadRecord {
    pub branch: String,
    pub snapshot_id: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNodeRecord {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub qualified: String,
    pub module: Option<String>,
    pub file_root_id: Option<String>,
    pub file_path: Option<String>,
    pub name_offset: Option<i64>,
    pub sig_end: Option<i64>,
    pub src_start: Option<i64>,
    pub src_end: Option<i64>,
    pub dispatch: Option<String>,
    pub is_export: Option<bool>,
    pub addressable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphEdgeRecord {
    pub from_id: String,
    pub to_id: String,
    pub kind: String,
    pub provenance: String,
    pub call_start: Option<i64>,
    pub call_end: Option<i64>,
    pub call_absent: Option<String>,
    pub crosses: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphFileRecord {
    pub root_id: String,
    pub path: String,
    pub content_hash: [u8; 32],
    pub fingerprint: u64,
    pub sig_hash: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphUnresolvedCallRecord {
    pub target_scope: String,
    pub method_lower: String,
    pub caller_root_id: String,
    pub caller_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphDynamicCallRecord {
    pub caller_id: String,
    pub method_lower: String,
    pub caller_root_id: String,
    pub caller_path: String,
    pub count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphDynamicQueryRecord {
    pub node_id: String,
    pub file_root_id: String,
    pub file_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphOverviewCounts {
    pub nodes: usize,
    pub methods: usize,
    pub modules: usize,
    pub mdos: usize,
    pub attributes: usize,
    pub tabular_sections: usize,
    pub forms: usize,
    pub form_items: usize,
    pub form_attributes: usize,
    pub edges: usize,
    pub client_to_server_edges: usize,
    pub edge_provenance: BTreeMap<String, usize>,
    pub top_in_degree_ids: Vec<(String, usize)>,
}

#[derive(Debug, Clone)]
pub struct GraphPublishInput<'a> {
    pub snapshot_id: &'a str,
    pub sqlite_schema_version: u32,
    pub branch: Option<&'a str>,
    pub commit_sha: Option<&'a str>,
    pub parent_snapshot_id: Option<&'a str>,
    pub fingerprint: u64,
    pub topology_fp: u64,
    pub platform_help_fp: u64,
    pub casing_variants: &'a [String],
    pub unread_paths_json: &'a str,
    pub nodes: &'a [GraphNodeRecord],
    pub edges: &'a [GraphEdgeRecord],
    pub in_degrees: &'a [(String, usize)],
    pub files: &'a [GraphFileRecord],
    pub unresolved_calls: &'a [GraphUnresolvedCallRecord],
    pub dynamic_calls: &'a [GraphDynamicCallRecord],
    pub dynamic_queries: &'a [GraphDynamicQueryRecord],
    /// When true, deleting the previous head of `branch` (if no other branch head points at it)
    /// runs inside the same publish transaction after `graph_snapshot_heads` switches.
    pub prune_superseded: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphPublishReport {
    pub snapshot_id: String,
    pub branch: Option<String>,
    pub nodes: usize,
    pub edges: usize,
    pub in_degrees: usize,
    pub files: usize,
    pub unresolved_calls: usize,
    pub pruned_superseded_snapshot_id: Option<String>,
    pub non_head_snapshots: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphGcReport {
    pub executed: bool,
    pub kept_snapshots: usize,
    pub kept_heads: usize,
    pub kept_non_heads: usize,
    pub pruned_snapshot_ids: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PostgresGraphBaselineAdapter {
    schema: String,
    pool: Pool<PostgresConnectionManager<NoTls>>,
}

impl PostgresGraphBaselineAdapter {
    pub fn new(
        connection: &str,
        schema: impl Into<String>,
        pool_max: Option<u32>,
    ) -> Result<Self, SearchError> {
        let schema = schema.into();
        validate_identifier(&schema)?;
        let pg_config: postgres::Config = connection.parse().map_err(|err: postgres::Error| {
            SearchError::ExternalBaseline(format!("invalid postgres connection string: {err}"))
        })?;
        let env_pool_max = std::env::var("BSL_SEARCH_PG_POOL_MAX")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|v| *v >= 1 && *v <= 32);
        let max_size = pool_max.or(env_pool_max).unwrap_or(DEFAULT_POOL_MAX).clamp(1, 32);
        let manager = PostgresConnectionManager::new(pg_config, NoTls);
        let pool = Pool::builder()
            .max_size(max_size)
            .connection_timeout(Duration::from_secs(5))
            .build_unchecked(manager);
        Ok(Self { schema, pool })
    }

    pub fn schema(&self) -> &str {
        &self.schema
    }

    fn conn(
        &self,
    ) -> Result<r2d2_postgres::r2d2::PooledConnection<PostgresConnectionManager<NoTls>>, SearchError>
    {
        self.pool.get().map_err(|err| {
            SearchError::ExternalBaseline(format!("postgres graph baseline pool error: {err}"))
        })
    }

    fn table(&self, name: &str) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(name))
    }

    /// Run idempotent forward-only DDL migrations (requires `migrator` role).
    pub fn migrate(&self) -> Result<u32, SearchError> {
        let mut client = self.conn()?;
        // `pg_trgm` may already be installed in `public` by a superuser (#254); ignore permission errors if present.
        let _ = client.batch_execute("CREATE EXTENSION IF NOT EXISTS pg_trgm;");
        let mut tx = client
            .transaction()
            .map_err(|e| pg_err("starting graph baseline migration transaction", e))?;

        let schema_q = quote_ident(&self.schema);
        tx.batch_execute(&format!("CREATE SCHEMA IF NOT EXISTS {schema_q};"))
            .map_err(|e| pg_err("creating schema", e))?;

        let meta_tbl = self.table(SCHEMA_METADATA_TABLE);
        tx.batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {meta_tbl} (\
                setting TEXT PRIMARY KEY,\
                value TEXT NOT NULL\
            );"
        ))
        .map_err(|e| pg_err("creating _schema_metadata_", e))?;

        if let Some(existing) = read_metadata_version(&mut tx, &meta_tbl)? {
            if existing > GRAPH_PG_SCHEMA_VERSION {
                return Err(SearchError::ExternalBaseline(format!(
                    "graph baseline schema version {existing} is newer than supported {GRAPH_PG_SCHEMA_VERSION}"
                )));
            }
        }

        let snapshots = self.table("graph_snapshots");
        let heads = self.table("graph_snapshot_heads");
        let nodes = self.table("graph_nodes");
        let edges = self.table("graph_edges");
        let in_degree = self.table("graph_in_degree");
        let files = self.table("graph_files");
        let unresolved = self.table("graph_unresolved_calls");

        let ddl = format!(
            "\
            CREATE TABLE IF NOT EXISTS {snapshots} (\
                snapshot_id TEXT PRIMARY KEY,\
                schema_version INTEGER NOT NULL,\
                branch TEXT,\
                commit_sha TEXT,\
                parent_snapshot_id TEXT,\
                fingerprint BIGINT NOT NULL,\
                topology_fp BIGINT NOT NULL,\
                platform_help_fp BIGINT NOT NULL,\
                file_count BIGINT NOT NULL DEFAULT 0,\
                node_count BIGINT NOT NULL DEFAULT 0,\
                edge_count BIGINT NOT NULL DEFAULT 0,\
                casing_variants TEXT NOT NULL DEFAULT '',\
                unread_paths TEXT NOT NULL DEFAULT '[]',\
                created_at TIMESTAMPTZ NOT NULL DEFAULT now()\
            );\
            CREATE TABLE IF NOT EXISTS {heads} (\
                branch TEXT PRIMARY KEY,\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                updated_at TIMESTAMPTZ NOT NULL DEFAULT now()\
            );\
            CREATE TABLE IF NOT EXISTS {nodes} (\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                id TEXT NOT NULL,\
                kind TEXT NOT NULL,\
                name TEXT NOT NULL,\
                qualified TEXT NOT NULL,\
                module TEXT,\
                file_root_id TEXT,\
                file_path TEXT,\
                name_offset BIGINT,\
                sig_end BIGINT,\
                src_start BIGINT,\
                src_end BIGINT,\
                dispatch TEXT,\
                is_export SMALLINT,\
                addressable SMALLINT NOT NULL,\
                PRIMARY KEY (snapshot_id, id)\
            );\
            CREATE TABLE IF NOT EXISTS {edges} (\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                from_id TEXT NOT NULL,\
                to_id TEXT NOT NULL,\
                kind TEXT NOT NULL,\
                provenance TEXT NOT NULL,\
                call_start BIGINT,\
                call_end BIGINT,\
                call_absent TEXT,\
                crosses SMALLINT NOT NULL\
            );\
            CREATE TABLE IF NOT EXISTS {in_degree} (\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                id TEXT NOT NULL,\
                degree BIGINT NOT NULL,\
                PRIMARY KEY (snapshot_id, id)\
            );\
            CREATE TABLE IF NOT EXISTS {files} (\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                root_id TEXT NOT NULL,\
                path TEXT NOT NULL,\
                content_hash BYTEA NOT NULL,\
                fingerprint BIGINT NOT NULL,\
                sig_hash BIGINT,\
                PRIMARY KEY (snapshot_id, root_id, path)\
            );\
            CREATE TABLE IF NOT EXISTS {unresolved} (\
                snapshot_id TEXT NOT NULL REFERENCES {snapshots}(snapshot_id) ON DELETE CASCADE,\
                target_scope TEXT NOT NULL,\
                method_lower TEXT NOT NULL,\
                caller_root_id TEXT NOT NULL,\
                caller_path TEXT NOT NULL,\
                PRIMARY KEY (snapshot_id, target_scope, method_lower, caller_root_id, caller_path)\
            );\
            CREATE INDEX IF NOT EXISTS idx_gn_kind ON {nodes} (snapshot_id, kind);\
            CREATE INDEX IF NOT EXISTS idx_gn_file ON {nodes} (snapshot_id, file_root_id, file_path);\
            CREATE INDEX IF NOT EXISTS idx_gn_name_lower ON {nodes} (snapshot_id, lower(name));\
            CREATE INDEX IF NOT EXISTS idx_ge_from ON {edges} (snapshot_id, from_id);\
            CREATE INDEX IF NOT EXISTS idx_ge_to ON {edges} (snapshot_id, to_id);\
            CREATE INDEX IF NOT EXISTS idx_gid_deg ON {in_degree} (snapshot_id, degree DESC, id ASC);\
            CREATE INDEX IF NOT EXISTS idx_guc_lookup ON {unresolved} (snapshot_id, target_scope, method_lower);\
            "
        );
        tx.batch_execute(&ddl)
            .map_err(|e| pg_err("creating graph baseline tables and btree indexes", e))?;
        completeness::migrate_completeness_tables(self, &mut tx)?;

        // pg_trgm GIN indexes for fast server-side `resolve()` without scanning 2M+ rows.
        // Uses `public.gin_trgm_ops` (or unqualified `gin_trgm_ops` via search_path).
        let has_trgm: bool = tx
            .query_one("SELECT EXISTS(SELECT 1 FROM pg_extension WHERE extname = 'pg_trgm')", &[])
            .map(|r| r.get(0))
            .unwrap_or(false);
        if has_trgm {
            tx.batch_execute(&format!(
                "\
                CREATE INDEX IF NOT EXISTS idx_gn_id_trgm ON {nodes} USING gin (id gin_trgm_ops);\
                CREATE INDEX IF NOT EXISTS idx_gn_name_trgm ON {nodes} USING gin (name gin_trgm_ops);\
                CREATE INDEX IF NOT EXISTS idx_gn_qual_trgm ON {nodes} USING gin (qualified gin_trgm_ops);\
                "
            ))
            .map_err(|e| pg_err("creating pg_trgm GIN indexes on graph_nodes", e))?;
        }

        tx.execute(
            &format!(
                "INSERT INTO {meta_tbl} (setting, value) VALUES ($1, $2) \
                 ON CONFLICT (setting) DO UPDATE SET value = EXCLUDED.value"
            ),
            &[&GRAPH_SCHEMA_VERSION_SETTING, &GRAPH_PG_SCHEMA_VERSION.to_string()],
        )
        .map_err(|e| pg_err("recording graph_schema_version", e))?;

        tx.commit().map_err(|e| pg_err("committing graph baseline migration", e))?;
        Ok(GRAPH_PG_SCHEMA_VERSION)
    }

    /// Verify that the graph baseline schema is initialized and compatible (read-only).
    pub fn verify_ready(&self) -> Result<u32, SearchError> {
        let mut client = self.conn()?;
        let meta_tbl = self.table(SCHEMA_METADATA_TABLE);
        let version = read_metadata_version(&mut *client, &meta_tbl)?.ok_or_else(|| {
            SearchError::ExternalBaseline(format!(
                "graph baseline schema '{}' is not initialized (run `bsl-analyzer graph baseline admin migrate`)",
                self.schema
            ))
        })?;
        if version != GRAPH_PG_SCHEMA_VERSION {
            return Err(SearchError::ExternalBaseline(format!(
                "graph baseline schema '{}' version {version} != expected {GRAPH_PG_SCHEMA_VERSION}",
                self.schema
            )));
        }
        Ok(version)
    }

    /// Publish a graph snapshot strictly using DML (`writer` role — zero DDL!).
    /// Streams bulk rows with PostgreSQL `COPY ... FROM STDIN`.
    pub fn publish_snapshot(
        &self,
        input: &GraphPublishInput<'_>,
    ) -> Result<GraphPublishReport, SearchError> {
        if input.snapshot_id.trim().is_empty() {
            return Err(SearchError::ExternalBaseline(
                "graph snapshot_id must not be empty".to_owned(),
            ));
        }
        // Enforce portable `root_id` (no absolute host paths) identical to `bsl-search`.
        ensure_root_ids_portable(
            input
                .files
                .iter()
                .map(|f| f.root_id.as_str())
                .chain(input.nodes.iter().filter_map(|n| n.file_root_id.as_deref())),
        )?;

        self.verify_ready()?;

        let mut client = self.conn()?;
        let mut tx = client
            .transaction()
            .map_err(|e| pg_err("starting graph snapshot publish transaction", e))?;

        let snapshots = self.table("graph_snapshots");
        let nodes = self.table("graph_nodes");
        let edges = self.table("graph_edges");
        let in_degree = self.table("graph_in_degree");
        let files = self.table("graph_files");
        let unresolved = self.table("graph_unresolved_calls");

        // Serialize graph publish/prune mutations in this schema before `DELETE FROM graph_snapshots`
        // (whose `ON DELETE CASCADE` locks `graph_snapshot_heads`) so concurrent publishes never deadlock.
        retention::lock_graph_publish_schema(self, &mut tx)?;

        // Replace snapshot atomically if re-publishing the same snapshot_id.
        tx.execute(
            &format!("DELETE FROM {snapshots} WHERE snapshot_id = $1"),
            &[&input.snapshot_id],
        )
        .map_err(|e| pg_err("deleting previous graph snapshot with same id", e))?;

        let casing_joined = input.casing_variants.join("\n");
        tx.execute(
            &format!(
                "INSERT INTO {snapshots} (\
                    snapshot_id, schema_version, branch, commit_sha, parent_snapshot_id,\
                    fingerprint, topology_fp, platform_help_fp,\
                    file_count, node_count, edge_count, casing_variants, unread_paths\
                 ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13)"
            ),
            &[
                &input.snapshot_id,
                &(input.sqlite_schema_version as i32),
                &input.branch,
                &input.commit_sha,
                &input.parent_snapshot_id,
                &(input.fingerprint as i64),
                &(input.topology_fp as i64),
                &(input.platform_help_fp as i64),
                &(input.files.len() as i64),
                &(input.nodes.len() as i64),
                &(input.edges.len() as i64),
                &casing_joined,
                &input.unread_paths_json,
            ],
        )
        .map_err(|e| pg_err("inserting graph_snapshots header", e))?;

        // Bulk COPY graph_nodes
        if !input.nodes.is_empty() {
            let mut writer = tx
                .copy_in(&format!(
                    "COPY {nodes} (snapshot_id, id, kind, name, name_lower, qualified, module, file_root_id, file_path, \
                     name_offset, sig_end, src_start, src_end, dispatch, is_export, addressable) FROM STDIN"
                ))
                .map_err(|e| pg_err("starting COPY graph_nodes", e))?;
            let mut line = String::with_capacity(512);
            for n in input.nodes {
                line.clear();
                push_copy_text(&mut line, input.snapshot_id);
                line.push('\t');
                push_copy_text(&mut line, &n.id);
                line.push('\t');
                push_copy_text(&mut line, &n.kind);
                line.push('\t');
                push_copy_text(&mut line, &n.name);
                line.push('\t');
                push_copy_text(&mut line, &n.name.fold_lower());
                line.push('\t');
                push_copy_text(&mut line, &n.qualified);
                line.push('\t');
                push_copy_opt_text(&mut line, n.module.as_deref());
                line.push('\t');
                push_copy_opt_text(&mut line, n.file_root_id.as_deref());
                line.push('\t');
                push_copy_opt_text(&mut line, n.file_path.as_deref());
                line.push('\t');
                push_copy_opt_i64(&mut line, n.name_offset);
                line.push('\t');
                push_copy_opt_i64(&mut line, n.sig_end);
                line.push('\t');
                push_copy_opt_i64(&mut line, n.src_start);
                line.push('\t');
                push_copy_opt_i64(&mut line, n.src_end);
                line.push('\t');
                push_copy_opt_text(&mut line, n.dispatch.as_deref());
                line.push('\t');
                push_copy_opt_i64(&mut line, n.is_export.map(|b| if b { 1 } else { 0 }));
                line.push('\t');
                line.push(if n.addressable { '1' } else { '0' });
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .map_err(|e| io_err("writing COPY graph_nodes row", e))?;
            }
            writer.finish().map_err(|e| pg_err("finishing COPY graph_nodes", e))?;
        }

        // Bulk COPY graph_edges
        if !input.edges.is_empty() {
            let mut writer = tx
                .copy_in(&format!(
                    "COPY {edges} (snapshot_id, from_id, to_id, kind, provenance, call_start, call_end, call_absent, crosses) FROM STDIN"
                ))
                .map_err(|e| pg_err("starting COPY graph_edges", e))?;
            let mut line = String::with_capacity(256);
            for e in input.edges {
                line.clear();
                push_copy_text(&mut line, input.snapshot_id);
                line.push('\t');
                push_copy_text(&mut line, &e.from_id);
                line.push('\t');
                push_copy_text(&mut line, &e.to_id);
                line.push('\t');
                push_copy_text(&mut line, &e.kind);
                line.push('\t');
                push_copy_text(&mut line, &e.provenance);
                line.push('\t');
                push_copy_opt_i64(&mut line, e.call_start);
                line.push('\t');
                push_copy_opt_i64(&mut line, e.call_end);
                line.push('\t');
                push_copy_opt_text(&mut line, e.call_absent.as_deref());
                line.push('\t');
                line.push(if e.crosses { '1' } else { '0' });
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .map_err(|err| io_err("writing COPY graph_edges row", err))?;
            }
            writer.finish().map_err(|e| pg_err("finishing COPY graph_edges", e))?;
        }

        // Bulk COPY graph_in_degree
        if !input.in_degrees.is_empty() {
            let mut writer = tx
                .copy_in(&format!("COPY {in_degree} (snapshot_id, id, degree) FROM STDIN"))
                .map_err(|e| pg_err("starting COPY graph_in_degree", e))?;
            let mut line = String::with_capacity(128);
            for (id, deg) in input.in_degrees {
                line.clear();
                push_copy_text(&mut line, input.snapshot_id);
                line.push('\t');
                push_copy_text(&mut line, id);
                line.push('\t');
                line.push_str(&deg.to_string());
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .map_err(|err| io_err("writing COPY graph_in_degree row", err))?;
            }
            writer.finish().map_err(|e| pg_err("finishing COPY graph_in_degree", e))?;
        }

        // Bulk COPY graph_files
        if !input.files.is_empty() {
            let mut writer = tx
                .copy_in(&format!(
                    "COPY {files} (snapshot_id, root_id, path, content_hash, fingerprint, sig_hash) FROM STDIN"
                ))
                .map_err(|e| pg_err("starting COPY graph_files", e))?;
            let mut line = String::with_capacity(256);
            for f in input.files {
                line.clear();
                push_copy_text(&mut line, input.snapshot_id);
                line.push('\t');
                push_copy_text(&mut line, &f.root_id);
                line.push('\t');
                push_copy_text(&mut line, &f.path);
                line.push('\t');
                // PostgreSQL text COPY hex format for BYTEA: `\\x<hex>`
                line.push_str("\\\\x");
                for b in &f.content_hash {
                    use std::fmt::Write as _;
                    let _ = write!(&mut line, "{b:02x}");
                }
                line.push('\t');
                line.push_str(&(f.fingerprint as i64).to_string());
                line.push('\t');
                push_copy_opt_i64(&mut line, f.sig_hash.map(|v| v as i64));
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .map_err(|err| io_err("writing COPY graph_files row", err))?;
            }
            writer.finish().map_err(|e| pg_err("finishing COPY graph_files", e))?;
        }

        // Bulk COPY graph_unresolved_calls
        if !input.unresolved_calls.is_empty() {
            let mut writer = tx
                .copy_in(&format!(
                    "COPY {unresolved} (snapshot_id, target_scope, method_lower, caller_root_id, caller_path) FROM STDIN"
                ))
                .map_err(|e| pg_err("starting COPY graph_unresolved_calls", e))?;
            let mut line = String::with_capacity(256);
            for u in input.unresolved_calls {
                line.clear();
                push_copy_text(&mut line, input.snapshot_id);
                line.push('\t');
                push_copy_text(&mut line, &u.target_scope);
                line.push('\t');
                push_copy_text(&mut line, &u.method_lower);
                line.push('\t');
                push_copy_text(&mut line, &u.caller_root_id);
                line.push('\t');
                push_copy_text(&mut line, &u.caller_path);
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .map_err(|err| io_err("writing COPY graph_unresolved_calls row", err))?;
            }
            writer.finish().map_err(|e| pg_err("finishing COPY graph_unresolved_calls", e))?;
        }

        completeness::copy_completeness_tables(
            self,
            &mut tx,
            input.snapshot_id,
            input.dynamic_calls,
            input.dynamic_queries,
        )?;

        let (pruned_superseded_snapshot_id, non_head_snapshots) =
            retention::switch_head_and_prune_superseded(
                self,
                &mut tx,
                input.branch,
                input.snapshot_id,
                input.prune_superseded,
            )?;

        tx.commit().map_err(|e| pg_err("committing graph snapshot publish", e))?;

        Ok(GraphPublishReport {
            snapshot_id: input.snapshot_id.to_owned(),
            branch: input.branch.map(str::to_owned),
            nodes: input.nodes.len(),
            edges: input.edges.len(),
            in_degrees: input.in_degrees.len(),
            files: input.files.len(),
            unresolved_calls: input.unresolved_calls.len(),
            pruned_superseded_snapshot_id,
            non_head_snapshots,
        })
    }

    pub fn list_snapshots(&self) -> Result<Vec<GraphSnapshotRecord>, SearchError> {
        let mut client = self.conn()?;
        let snapshots = self.table("graph_snapshots");
        let rows = client
            .query(
                &format!(
                    "SELECT snapshot_id, schema_version, branch, commit_sha, parent_snapshot_id,\
                            fingerprint, topology_fp, platform_help_fp,\
                            file_count, node_count, edge_count, casing_variants, unread_paths,\
                            to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                     FROM {snapshots} ORDER BY created_at DESC, snapshot_id DESC"
                ),
                &[],
            )
            .map_err(|e| pg_err("listing graph_snapshots", e))?;
        Ok(rows.iter().map(row_to_snapshot).collect())
    }

    pub fn list_heads(&self) -> Result<Vec<GraphHeadRecord>, SearchError> {
        let mut client = self.conn()?;
        let heads = self.table("graph_snapshot_heads");
        let rows = client
            .query(
                &format!(
                    "SELECT branch, snapshot_id, \
                            to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') \
                     FROM {heads} ORDER BY branch ASC"
                ),
                &[],
            )
            .map_err(|e| pg_err("listing graph_snapshot_heads", e))?;
        Ok(rows
            .into_iter()
            .map(|r| GraphHeadRecord {
                branch: r.get(0),
                snapshot_id: r.get(1),
                updated_at: r.get(2),
            })
            .collect())
    }

    /// Resolve active snapshot by explicit `snapshot_id`, then exact `commit_sha`,
    /// then `branch` head, then `develop`/`main`/`master` head, then most recent snapshot.
    pub fn resolve_snapshot(
        &self,
        branch: Option<&str>,
        commit_sha: Option<&str>,
        snapshot_id: Option<&str>,
    ) -> Result<Option<GraphSnapshotRecord>, SearchError> {
        let mut client = self.conn()?;
        let snapshots = self.table("graph_snapshots");
        let heads = self.table("graph_snapshot_heads");
        let select_cols =
            "s.snapshot_id, s.schema_version, s.branch, s.commit_sha, s.parent_snapshot_id,\
            s.fingerprint, s.topology_fp, s.platform_help_fp,\
            s.file_count, s.node_count, s.edge_count, s.casing_variants, s.unread_paths,\
            to_char(s.created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

        if let Some(id) = snapshot_id.map(str::trim).filter(|s| !s.is_empty()) {
            let row = client
                .query_opt(
                    &format!("SELECT {select_cols} FROM {snapshots} s WHERE s.snapshot_id = $1"),
                    &[&id],
                )
                .map_err(|e| pg_err("resolving explicit graph snapshot", e))?;
            return Ok(row.as_ref().map(row_to_snapshot));
        }

        if let Some(sha) = commit_sha.map(str::trim).filter(|s| !s.is_empty()) {
            let row = client
                .query_opt(
                    &format!(
                        "SELECT {select_cols} FROM {snapshots} s \
                         WHERE s.commit_sha = $1 \
                         ORDER BY s.created_at DESC, s.snapshot_id DESC LIMIT 1"
                    ),
                    &[&sha],
                )
                .map_err(|e| pg_err("resolving graph snapshot by commit_sha", e))?;
            if let Some(r) = row {
                return Ok(Some(row_to_snapshot(&r)));
            }
        }

        let mut candidate_branches: Vec<&str> = Vec::new();
        if let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty()) {
            candidate_branches.push(b);
        }
        for fallback in ["develop", "main", "master"] {
            if !candidate_branches.contains(&fallback) {
                candidate_branches.push(fallback);
            }
        }
        for br in candidate_branches {
            let row = client
                .query_opt(
                    &format!(
                        "SELECT {select_cols} FROM {heads} h \
                         JOIN {snapshots} s ON s.snapshot_id = h.snapshot_id \
                         WHERE h.branch = $1"
                    ),
                    &[&br],
                )
                .map_err(|e| pg_err("resolving graph branch head", e))?;
            if let Some(r) = row {
                return Ok(Some(row_to_snapshot(&r)));
            }
        }

        let row = client
            .query_opt(
                &format!(
                    "SELECT {select_cols} FROM {snapshots} s \
                     ORDER BY s.created_at DESC, s.snapshot_id DESC LIMIT 1"
                ),
                &[],
            )
            .map_err(|e| pg_err("resolving latest graph snapshot", e))?;
        Ok(row.as_ref().map(row_to_snapshot))
    }

    pub fn prune_snapshots(
        &self,
        keep_last: usize,
        execute: bool,
    ) -> Result<GraphGcReport, SearchError> {
        retention::prune_snapshots(self, keep_last, execute)
    }

    pub fn overview_counts(
        &self,
        snapshot_id: &str,
        top_n: usize,
    ) -> Result<GraphOverviewCounts, SearchError> {
        let nodes = self.table("graph_nodes");
        let edges = self.table("graph_edges");
        let in_degree = self.table("graph_in_degree");

        retention::read_snapshot_consistent(
            self,
            snapshot_id,
            |out: &GraphOverviewCounts| out.nodes == 0 && out.edges == 0,
            |tx| {
                let mut out = GraphOverviewCounts::default();

                // 1. Node counts grouped by kind.
                let kind_rows = tx
                    .query(
                        &format!(
                            "SELECT kind, COUNT(*)::BIGINT FROM {nodes} WHERE snapshot_id = $1 GROUP BY kind"
                        ),
                        &[&snapshot_id],
                    )
                    .map_err(|e| pg_err("counting graph_nodes by kind", e))?;
                for row in kind_rows {
                    let kind: String = row.get(0);
                    let cnt = row.get::<_, i64>(1).max(0) as usize;
                    out.nodes += cnt;
                    match kind.as_str() {
                        "method" => out.methods = cnt,
                        "mdo" => out.mdos = cnt,
                        "attribute" => out.attributes = cnt,
                        "tabular_section" => out.tabular_sections = cnt,
                        "form" => out.forms = cnt,
                        "form_item" => out.form_items = cnt,
                        "form_attribute" => out.form_attributes = cnt,
                        _ => {}
                    }
                }

                // Distinct modules: union of stored module ids and owning module prefix of `method/<scope>/<name>`.
                let mod_count: i64 = tx
                    .query_one(
                        &format!(
                            "SELECT COUNT(DISTINCT mod_id)::BIGINT FROM (\
                                SELECT id AS mod_id FROM {nodes} WHERE snapshot_id = $1 AND kind = 'module' \
                                UNION \
                                SELECT 'module/' || regexp_replace(substring(id FROM 8), '/[^/]+$', '') AS mod_id \
                                FROM {nodes} WHERE snapshot_id = $1 AND kind = 'method' AND id LIKE 'method/%/%'\
                             ) m"
                        ),
                        &[&snapshot_id],
                    )
                    .map_err(|e| pg_err("counting distinct modules", e))?
                    .get(0);
                out.modules = mod_count.max(0) as usize;

                // 2. Edge counts + provenance breakdown.
                let prov_rows = tx
                    .query(
                        &format!(
                            "SELECT provenance, COUNT(*)::BIGINT, COALESCE(SUM(CASE WHEN crosses <> 0 THEN 1 ELSE 0 END), 0)::BIGINT \
                             FROM {edges} WHERE snapshot_id = $1 GROUP BY provenance"
                        ),
                        &[&snapshot_id],
                    )
                    .map_err(|e| pg_err("counting graph_edges by provenance", e))?;
                for row in prov_rows {
                    let prov: String = row.get(0);
                    let cnt = row.get::<_, i64>(1).max(0) as usize;
                    let crosses = row.get::<_, i64>(2).max(0) as usize;
                    out.edges += cnt;
                    out.client_to_server_edges += crosses;
                    out.edge_provenance.insert(prov, cnt);
                }

                // 3. Top-N by centrality.
                if top_n > 0 {
                    let top_rows = tx
                        .query(
                            &format!(
                                "SELECT id, degree FROM {in_degree} WHERE snapshot_id = $1 \
                                 ORDER BY degree DESC, id ASC LIMIT $2"
                            ),
                            &[&snapshot_id, &(top_n as i64)],
                        )
                        .map_err(|e| pg_err("fetching top centrality nodes", e))?;
                    out.top_in_degree_ids = top_rows
                        .into_iter()
                        .map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1).max(0) as usize))
                        .collect();
                }

                Ok(out)
            },
        )
    }

    pub fn fetch_node(
        &self,
        snapshot_id: &str,
        id: &str,
    ) -> Result<Option<GraphNodeRecord>, SearchError> {
        retention::fetch_node_consistent(self, snapshot_id, id)
    }

    /// Streams matching method rows with the hash from the same immutable snapshot.
    /// The caller can discard hidden roots and stale files before applying its result cap.
    /// A named lookup uses an exact id; a dictionary lookup matches the final query segment.
    pub fn visit_hashed_methods(
        &self,
        snapshot_id: &str,
        query: &str,
        exact_id: bool,
        mut visit: impl FnMut(GraphNodeRecord, [u8; 32]),
    ) -> Result<(), SearchError> {
        use postgres::fallible_iterator::FallibleIterator;

        let nodes = self.table("graph_nodes");
        let files = self.table("graph_files");
        let (predicate, value) = if exact_id {
            ("n.id=$2", query.to_owned())
        } else {
            // The lower-level ranker also matches qualified dotted spellings.
            // Their final name is present in the stored id of every possible match.
            let tail = query.rsplit(['/', '.']).find(|seg| !seg.is_empty()).unwrap_or(query);
            ("n.id ILIKE $2 ESCAPE '\\'", format!("%{}%", escape_like(tail)))
        };
        let sql = format!(
            "SELECT n.id,n.kind,n.name,n.qualified,n.module,n.file_root_id,n.file_path,
                    n.name_offset,n.sig_end,n.src_start,n.src_end,n.dispatch,n.is_export,n.addressable,f.content_hash
             FROM {nodes} n JOIN {files} f ON f.snapshot_id=n.snapshot_id
                 AND f.root_id=n.file_root_id AND f.path=n.file_path
             WHERE n.snapshot_id=$1 AND {predicate} AND n.kind='method' AND n.addressable<>0"
        );
        retention::read_snapshot_consistent(
            self,
            snapshot_id,
            |visited| *visited == 0,
            |tx| {
                let mut rows = tx
                    .query_raw(&sql, [snapshot_id, value.as_str()])
                    .map_err(|error| pg_err("reading graph methods with file hashes", error))?;
                let mut visited = 0usize;
                while let Some(row) =
                    rows.next().map_err(|error| pg_err("reading a graph method", error))?
                {
                    visited += 1;
                    if let Ok(hash) = row.get::<_, Vec<u8>>(14).try_into() {
                        visit(row_to_node(&row), hash);
                    }
                }
                Ok(visited)
            },
        )?;
        Ok(())
    }

    pub fn fetch_nodes_batch(
        &self,
        snapshot_id: &str,
        ids: &[String],
    ) -> Result<HashMap<String, GraphNodeRecord>, SearchError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let nodes = self.table("graph_nodes");
        retention::read_snapshot_consistent(self, snapshot_id, HashMap::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, kind, name, qualified, module, file_root_id, file_path, \
                                name_offset, sig_end, src_start, src_end, dispatch, is_export, addressable \
                         FROM {nodes} WHERE snapshot_id = $1 AND id = ANY($2)"
                    ),
                    &[&snapshot_id, &ids],
                )
                .map_err(|e| pg_err("batch fetching graph nodes", e))?;
            let mut map = HashMap::with_capacity(rows.len());
            for row in &rows {
                let rec = row_to_node(row);
                map.insert(rec.id.clone(), rec);
            }
            Ok(map)
        })
    }

    pub fn fetch_nodes_by_kind_prefix(
        &self,
        snapshot_id: &str,
        kind: &str,
        prefix: &str,
    ) -> Result<Vec<GraphNodeRecord>, SearchError> {
        let nodes = self.table("graph_nodes");
        let like_pattern = format!("{}%", escape_like(prefix));
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, kind, name, qualified, module, file_root_id, file_path, \
                                name_offset, sig_end, src_start, src_end, dispatch, is_export, addressable \
                         FROM {nodes} WHERE snapshot_id = $1 AND kind = $2 AND id LIKE $3 ESCAPE '\\'"
                    ),
                    &[&snapshot_id, &kind, &like_pattern],
                )
                .map_err(|e| pg_err("fetching graph nodes by kind/prefix", e))?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    pub fn synthesize_module_first_member(
        &self,
        snapshot_id: &str,
        lo: &str,
        hi: &str,
    ) -> Result<Option<ModuleFirstMember>, SearchError> {
        retention::synthesize_module_first_member_consistent(self, snapshot_id, lo, hi)
    }

    pub fn module_members(
        &self,
        snapshot_id: &str,
        lo: &str,
        hi: &str,
    ) -> Result<Vec<(String, String, Option<bool>)>, SearchError> {
        let nodes = self.table("graph_nodes");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, name, is_export FROM {nodes} \
                         WHERE snapshot_id = $1 AND kind = 'method' AND id >= $2 AND id < $3 \
                         ORDER BY name"
                    ),
                    &[&snapshot_id, &lo, &hi],
                )
                .map_err(|e| pg_err("listing module members", e))?;
            Ok(rows
                .into_iter()
                .map(|r| {
                    (
                        r.get::<_, String>(0),
                        r.get::<_, String>(1),
                        r.get::<_, Option<i16>>(2).map(|v| v != 0),
                    )
                })
                .collect())
        })
    }

    /// Batched edge fetch for a BFS frontier (1–2 indexed SQL queries per hop, zero N+1).
    pub fn directed_edges_batch(
        &self,
        snapshot_id: &str,
        frontier: &[String],
        include_out: bool,
        include_in: bool,
        kind_filter: &[String],
    ) -> Result<Vec<GraphEdgeRecord>, SearchError> {
        if frontier.is_empty() || (!include_out && !include_in) {
            return Ok(Vec::new());
        }
        let edges = self.table("graph_edges");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let mut out = Vec::new();
            for (enabled, col, ctx) in [
                (include_out, "from_id", "batch fetching outgoing graph edges"),
                (include_in, "to_id", "batch fetching incoming graph edges"),
            ] {
                if !enabled {
                    continue;
                }
                let (sql, params): (String, Vec<&(dyn postgres::types::ToSql + Sync)>) =
                    if kind_filter.is_empty() {
                        (
                        format!(
                            "SELECT from_id, to_id, kind, provenance, call_start, call_end, call_absent, crosses \
                             FROM {edges} WHERE snapshot_id = $1 AND {col} = ANY($2)"
                        ),
                        vec![&snapshot_id, &frontier],
                    )
                    } else {
                        (
                        format!(
                            "SELECT from_id, to_id, kind, provenance, call_start, call_end, call_absent, crosses \
                             FROM {edges} WHERE snapshot_id = $1 AND {col} = ANY($2) AND kind = ANY($3)"
                        ),
                        vec![&snapshot_id, &frontier, &kind_filter],
                    )
                    };
                let rows = tx.query(&sql, &params).map_err(|e| pg_err(ctx, e))?;
                out.extend(rows.iter().map(row_to_edge));
            }
            Ok(out)
        })
    }

    pub fn in_degree_batch(
        &self,
        snapshot_id: &str,
        ids: &[String],
    ) -> Result<HashMap<String, usize>, SearchError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let in_degree = self.table("graph_in_degree");
        retention::read_snapshot_consistent(self, snapshot_id, HashMap::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, degree FROM {in_degree} WHERE snapshot_id = $1 AND id = ANY($2)"
                    ),
                    &[&snapshot_id, &ids],
                )
                .map_err(|e| pg_err("batch fetching graph_in_degree", e))?;
            let mut map = HashMap::with_capacity(rows.len());
            for row in rows {
                let id: String = row.get(0);
                let deg = row.get::<_, i64>(1).max(0) as usize;
                map.insert(id, deg);
            }
            Ok(map)
        })
    }

    /// Server-side `resolve()` candidate retrieval using `pg_trgm` GIN + `lower(name)`
    /// without transferring 2.1M rows over the wire. Returns `(id, kind)` pairs ready for
    /// exact ranking by `ide::ResolveRanker`.
    pub fn resolve_candidates(
        &self,
        snapshot_id: &str,
        query: &str,
        candidate_cap: Option<usize>,
    ) -> Result<Vec<(String, String)>, SearchError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let nodes = self.table("graph_nodes");
        let cap = candidate_cap
            .map(|c| c.clamp(100, 20_000) as i64)
            .unwrap_or(DEFAULT_RESOLVE_CANDIDATE_CAP);

        // Extract the most selective segment (after last `/` or `.`) alongside the full query
        // so queries like `module/common/Foo` or `CommonModule.Bar` hit pg_trgm cleanly.
        let tail = trimmed.rsplit(['/', '.']).find(|seg| !seg.is_empty()).unwrap_or(trimmed);
        let lower_q = trimmed.to_lowercase();
        let lower_tail = tail.to_lowercase();
        let like_full = format!("%{}%", escape_like(trimmed));
        let like_tail = format!("%{}%", escape_like(tail));

        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT id, kind FROM {nodes} \
                         WHERE snapshot_id = $1 \
                           AND (\
                               lower(name) = $2 \
                               OR lower(name) = $3 \
                               OR id ILIKE $4 ESCAPE '\\' \
                               OR name ILIKE $5 ESCAPE '\\' \
                               OR qualified ILIKE $4 ESCAPE '\\'\
                           ) \
                         LIMIT $6"
                    ),
                    &[&snapshot_id, &lower_q, &lower_tail, &like_full, &like_tail, &cap],
                )
                .map_err(|e| pg_err("querying resolve candidates via pg_trgm", e))?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
        })
    }

    pub fn referencing_files(
        &self,
        snapshot_id: &str,
        mdo_id: &str,
        attr_lo: &str,
        attr_hi: &str,
    ) -> Result<Vec<(String, String)>, SearchError> {
        let nodes = self.table("graph_nodes");
        let edges = self.table("graph_edges");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT DISTINCT n.file_root_id, n.file_path \
                         FROM {edges} e \
                         JOIN {nodes} n ON n.snapshot_id = e.snapshot_id AND n.id = e.from_id \
                         WHERE e.snapshot_id = $1 \
                           AND (e.to_id = $2 OR (e.to_id >= $3 AND e.to_id < $4)) \
                           AND n.kind IN ('method', 'module') \
                           AND n.file_root_id IS NOT NULL AND n.file_path IS NOT NULL \
                         ORDER BY n.file_root_id, n.file_path"
                    ),
                    &[&snapshot_id, &mdo_id, &attr_lo, &attr_hi],
                )
                .map_err(|e| pg_err("querying referencing_files", e))?;
            Ok(rows.into_iter().map(|r| (r.get(0), r.get(1))).collect())
        })
    }

    pub fn list_files(&self, snapshot_id: &str) -> Result<Vec<GraphFileRecord>, SearchError> {
        let files = self.table("graph_files");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT root_id, path, content_hash, fingerprint, sig_hash \
                         FROM {files} WHERE snapshot_id = $1"
                    ),
                    &[&snapshot_id],
                )
                .map_err(|e| pg_err("listing graph_files manifest", e))?;
            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let hash_bytes: Vec<u8> = row.get(2);
                let mut content_hash = [0u8; 32];
                if hash_bytes.len() == 32 {
                    content_hash.copy_from_slice(&hash_bytes);
                }
                out.push(GraphFileRecord {
                    root_id: row.get(0),
                    path: row.get(1),
                    content_hash,
                    fingerprint: row.get::<_, i64>(3) as u64,
                    sig_hash: row.get::<_, Option<i64>>(4).map(|v| v as u64),
                });
            }
            Ok(out)
        })
    }

    /// Fetch all node ids belonging to a set of `(root_id, path)` file keys in PG baseline.
    pub fn node_ids_for_files(
        &self,
        snapshot_id: &str,
        files: &[(String, String)],
    ) -> Result<Vec<String>, SearchError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let nodes = self.table("graph_nodes");
        let root_ids: Vec<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
        let paths: Vec<&str> = files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT n.id FROM {nodes} n \
                         JOIN unnest($2::text[], $3::text[]) AS f(root_id, path) \
                           ON n.file_root_id = f.root_id AND n.file_path = f.path \
                         WHERE n.snapshot_id = $1"
                    ),
                    &[&snapshot_id, &root_ids, &paths],
                )
                .map_err(|e| pg_err("fetching node ids for changed files", e))?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }

    /// Compute `affected_callers` (`caller_delta`) for signature-changed files via PG
    /// `graph_edges (to_id)` and `graph_unresolved_calls (target_scope, method_lower)`.
    pub fn affected_callers(
        &self,
        snapshot_id: &str,
        changed_node_ids: &[String],
        target_scopes: &[String],
        method_lowers: &[String],
    ) -> Result<Vec<(String, String)>, SearchError> {
        let nodes = self.table("graph_nodes");
        let edges = self.table("graph_edges");
        let unresolved = self.table("graph_unresolved_calls");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let mut callers: HashSet<(String, String)> = HashSet::new();

            if !changed_node_ids.is_empty() {
                let rows = tx
                    .query(
                        &format!(
                            "SELECT DISTINCT n.file_root_id, n.file_path \
                             FROM {edges} e \
                             JOIN {nodes} n ON n.snapshot_id = e.snapshot_id AND n.id = e.from_id \
                             WHERE e.snapshot_id = $1 AND e.to_id = ANY($2) \
                               AND n.file_root_id IS NOT NULL AND n.file_path IS NOT NULL"
                        ),
                        &[&snapshot_id, &changed_node_ids],
                    )
                    .map_err(|e| pg_err("querying affected callers from graph_edges", e))?;
                for r in rows {
                    callers.insert((r.get(0), r.get(1)));
                }
            }

            if !target_scopes.is_empty() && !method_lowers.is_empty() {
                let rows = tx
                    .query(
                        &format!(
                            "SELECT DISTINCT caller_root_id, caller_path \
                             FROM {unresolved} \
                             WHERE snapshot_id = $1 \
                               AND target_scope = ANY($2) \
                               AND method_lower = ANY($3)"
                        ),
                        &[&snapshot_id, &target_scopes, &method_lowers],
                    )
                    .map_err(|e| {
                        pg_err("querying affected callers from graph_unresolved_calls", e)
                    })?;
                for r in rows {
                    callers.insert((r.get(0), r.get(1)));
                }
            }

            let mut list: Vec<(String, String)> = callers.into_iter().collect();
            list.sort();
            Ok(list)
        })
    }

    /// Fetch outgoing edges of a set of masked node IDs so local overlay can compute
    /// exact negative `in_degree` deltas when replacing or deleting those nodes.
    pub fn outgoing_targets_for_nodes(
        &self,
        snapshot_id: &str,
        from_ids: &[String],
    ) -> Result<Vec<(String, usize)>, SearchError> {
        if from_ids.is_empty() {
            return Ok(Vec::new());
        }
        let edges = self.table("graph_edges");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT to_id, COUNT(*)::BIGINT FROM {edges} \
                         WHERE snapshot_id = $1 AND from_id = ANY($2) GROUP BY to_id"
                    ),
                    &[&snapshot_id, &from_ids],
                )
                .map_err(|e| pg_err("fetching outgoing target counts for masked nodes", e))?;
            Ok(rows
                .into_iter()
                .map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1).max(0) as usize))
                .collect())
        })
    }

    /// Fetch full node records belonging to a set of `(root_id, path)` file keys in PG baseline.
    pub fn nodes_for_files(
        &self,
        snapshot_id: &str,
        files: &[(String, String)],
    ) -> Result<Vec<GraphNodeRecord>, SearchError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let nodes = self.table("graph_nodes");
        let root_ids: Vec<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
        let paths: Vec<&str> = files.iter().map(|(_, p)| p.as_str()).collect();
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT n.id, n.kind, n.name, n.qualified, n.module, n.file_root_id, \
                                n.file_path, n.name_offset, n.sig_end, n.src_start, n.src_end, \
                                n.dispatch, n.is_export, n.addressable \
                         FROM {nodes} n \
                         JOIN unnest($2::text[], $3::text[]) AS f(root_id, path) \
                           ON n.file_root_id = f.root_id AND n.file_path = f.path \
                         WHERE n.snapshot_id = $1"
                    ),
                    &[&snapshot_id, &root_ids, &paths],
                )
                .map_err(|e| pg_err("fetching node records for masked files", e))?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    /// Fetch full outgoing edge records for a set of masked node IDs.
    pub fn outgoing_edges_for_nodes(
        &self,
        snapshot_id: &str,
        from_ids: &[String],
    ) -> Result<Vec<GraphEdgeRecord>, SearchError> {
        if from_ids.is_empty() {
            return Ok(Vec::new());
        }
        let edges = self.table("graph_edges");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT from_id, to_id, kind, provenance, call_start, call_end, \
                                call_absent, crosses \
                         FROM {edges} \
                         WHERE snapshot_id = $1 AND from_id = ANY($2)"
                    ),
                    &[&snapshot_id, &from_ids],
                )
                .map_err(|e| pg_err("fetching outgoing edges for masked nodes", e))?;
            Ok(rows.iter().map(row_to_edge).collect())
        })
    }

    /// Fetch all callers in `graph_unresolved_calls` targeting any of the given scopes
    /// (used when a previously unreadable module becomes readable).
    pub fn unresolved_callers_for_scopes(
        &self,
        snapshot_id: &str,
        target_scopes: &[String],
    ) -> Result<Vec<(String, String)>, SearchError> {
        if target_scopes.is_empty() {
            return Ok(Vec::new());
        }
        let unresolved = self.table("graph_unresolved_calls");
        retention::read_snapshot_consistent(self, snapshot_id, Vec::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!(
                        "SELECT DISTINCT caller_root_id, caller_path \
                         FROM {unresolved} \
                         WHERE snapshot_id = $1 AND target_scope = ANY($2)"
                    ),
                    &[&snapshot_id, &target_scopes],
                )
                .map_err(|e| pg_err("querying unresolved callers by scope", e))?;
            let mut list: Vec<(String, String)> =
                rows.into_iter().map(|r| (r.get(0), r.get(1))).collect();
            list.sort();
            list.dedup();
            Ok(list)
        })
    }

    /// Return the subset of `ids` that already exist in `graph_nodes` for `snapshot_id`.
    pub fn existing_node_ids(
        &self,
        snapshot_id: &str,
        ids: &[String],
    ) -> Result<HashSet<String>, SearchError> {
        if ids.is_empty() {
            return Ok(HashSet::new());
        }
        let nodes = self.table("graph_nodes");
        retention::read_snapshot_consistent(self, snapshot_id, HashSet::is_empty, |tx| {
            let rows = tx
                .query(
                    &format!("SELECT id FROM {nodes} WHERE snapshot_id = $1 AND id = ANY($2)"),
                    &[&snapshot_id, &ids],
                )
                .map_err(|e| pg_err("checking existing node ids", e))?;
            Ok(rows.into_iter().map(|r| r.get(0)).collect())
        })
    }
}

fn read_metadata_version<C: GenericClient>(
    client: &mut C,
    meta_tbl: &str,
) -> Result<Option<u32>, SearchError> {
    let exists: bool = client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&meta_tbl])
        .map_err(|e| pg_err("probing _schema_metadata_ existence", e))?
        .get(0);
    if !exists {
        return Ok(None);
    }
    let row = client
        .query_opt(
            &format!("SELECT value FROM {meta_tbl} WHERE setting = $1"),
            &[&GRAPH_SCHEMA_VERSION_SETTING],
        )
        .map_err(|e| pg_err("reading graph_schema_version", e))?;
    match row {
        Some(r) => {
            let raw: String = r.get(0);
            let parsed = raw.trim().parse::<u32>().map_err(|_| {
                SearchError::ExternalBaseline(format!("invalid graph_schema_version '{raw}'"))
            })?;
            Ok(Some(parsed))
        }
        None => Ok(None),
    }
}

fn row_to_snapshot(r: &Row) -> GraphSnapshotRecord {
    let casing_raw: String = r.get(11);
    let casing_variants =
        casing_raw.lines().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect();
    GraphSnapshotRecord {
        snapshot_id: r.get(0),
        schema_version: r.get::<_, i32>(1).max(0) as u32,
        branch: r.get(2),
        commit_sha: r.get(3),
        parent_snapshot_id: r.get(4),
        fingerprint: r.get::<_, i64>(5) as u64,
        topology_fp: r.get::<_, i64>(6) as u64,
        platform_help_fp: r.get::<_, i64>(7) as u64,
        file_count: r.get::<_, i64>(8).max(0) as usize,
        node_count: r.get::<_, i64>(9).max(0) as usize,
        edge_count: r.get::<_, i64>(10).max(0) as usize,
        casing_variants,
        unread_paths_json: r.get(12),
        created_at: r.get(13),
    }
}

fn row_to_node(r: &Row) -> GraphNodeRecord {
    GraphNodeRecord {
        id: r.get(0),
        kind: r.get(1),
        name: r.get(2),
        qualified: r.get(3),
        module: r.get(4),
        file_root_id: r.get(5),
        file_path: r.get(6),
        name_offset: r.get(7),
        sig_end: r.get(8),
        src_start: r.get(9),
        src_end: r.get(10),
        dispatch: r.get(11),
        is_export: r.get::<_, Option<i16>>(12).map(|v| v != 0),
        addressable: r.get::<_, i16>(13) != 0,
    }
}

fn row_to_edge(r: &Row) -> GraphEdgeRecord {
    GraphEdgeRecord {
        from_id: r.get(0),
        to_id: r.get(1),
        kind: r.get(2),
        provenance: r.get(3),
        call_start: r.get(4),
        call_end: r.get(5),
        call_absent: r.get(6),
        crosses: r.get::<_, i16>(7) != 0,
    }
}

fn validate_identifier(ident: &str) -> Result<(), SearchError> {
    if ident.is_empty() || ident.len() > 63 {
        return Err(SearchError::ExternalBaseline(format!(
            "invalid PostgreSQL schema identifier '{ident}'"
        )));
    }
    let mut chars = ident.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_lowercase() || first == '_')
        || !chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(SearchError::ExternalBaseline(format!(
            "invalid PostgreSQL schema identifier '{ident}'"
        )));
    }
    Ok(())
}

fn quote_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn push_copy_text(buf: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '\\' => buf.push_str("\\\\"),
            '\t' => buf.push_str("\\t"),
            '\n' => buf.push_str("\\n"),
            '\r' => buf.push_str("\\r"),
            _ => buf.push(ch),
        }
    }
}

fn push_copy_opt_text(buf: &mut String, s: Option<&str>) {
    match s {
        Some(v) => push_copy_text(buf, v),
        None => buf.push_str("\\N"),
    }
}

fn push_copy_opt_i64(buf: &mut String, v: Option<i64>) {
    match v {
        Some(n) => buf.push_str(&n.to_string()),
        None => buf.push_str("\\N"),
    }
}

fn pg_err(action: &str, err: postgres::Error) -> SearchError {
    SearchError::ExternalBaseline(format!("{action}: {err}"))
}

fn io_err(action: &str, err: std::io::Error) -> SearchError {
    SearchError::ExternalBaseline(format!("{action}: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_escaping_preserves_special_characters_and_nulls() {
        let mut buf = String::new();
        push_copy_text(&mut buf, "a\\b\tc\nd\re");
        assert_eq!(buf, "a\\\\b\\tc\\nd\\re");

        buf.clear();
        push_copy_opt_text(&mut buf, None);
        assert_eq!(buf, "\\N");

        buf.clear();
        push_copy_opt_i64(&mut buf, Some(42));
        assert_eq!(buf, "42");
    }

    #[test]
    fn identifier_validation_rejects_bad_schemas() {
        assert!(validate_identifier("bsl_erp_main").is_ok());
        assert!(validate_identifier("").is_err());
        assert!(validate_identifier("BadSchema").is_err());
        assert!(validate_identifier("bsl;drop").is_err());
        assert!(validate_identifier(&"a".repeat(64)).is_err());
    }
}
