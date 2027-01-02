mod baseline;
mod bm25;
mod context_dirty;
mod documents;
mod embeddings;
mod native_dim;
mod overlay;
mod reindex;
mod schema;
mod worktree;

#[cfg(test)]
use schema::ROOT_KEYED_TABLES;

use crate::document::Document;
use crate::domain::SourceSpan;
use crate::error::SearchError;
use crate::lifecycle::{Counts, Mutation, Outcome, Reason};
use crate::workspace_roots::{FileKey, CONFIGURATION_ROOT_ID};
use code_chunk::Chunk;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

pub struct Store {
    conn: Connection,
    path: PathBuf,
    startup_context_pending: AtomicBool,
    /// Monotonic sequence stamped on every `context_dirty` mark. A graph build captures this
    /// value at build start; its post-publish refresh then consumes ONLY marks whose `seq` is
    /// at or below that captured bound, so a drift landing after the build started is never
    /// cleared against the pre-drift graph. Shared as an `Arc` so the graph layer reads the
    /// same value the store maintains.
    ///
    /// Seqs are allocated by the DATABASE (the `mark_seq` row of `meta`, bumped in the same
    /// transaction as the mark itself), so any number of stores — reopened, standalone, or
    /// belonging to two daemon generations racing over one workspace — draw from one
    /// sequence and can never duplicate or lower a stamp. This atomic is a local mirror of
    /// the highest seq THIS store has observed: it is what the graph reads at build start to
    /// bound the marks its publish may consume. It only ever rises, and it lags the
    /// database whenever another writer allocates — the safe direction, since a bound below
    /// a mark leaves that mark pending for a later publish instead of clearing it against a
    /// graph that predates it.
    mark_seq: Arc<AtomicI64>,
    observed_clears: Arc<AtomicU64>,
    clear_observer_enabled: AtomicBool,
}

pub(crate) struct CollectionReplaceOutcome {
    pub(crate) committed_fingerprint: String,
    pub(crate) written: bool,
}

/// One chunk's `(id, symbol_name, kind, graph_context)` as read for a context re-render.
pub type ChunkContextRow = (i64, String, String, Option<String>);

/// One already-rendered context refresh write. The engine prepares these without a lease;
/// the store commits at most one bounded slice per fenced transaction.
pub(crate) enum ContextRefreshMutation {
    Mark { key: FileKey, seq: i64 },
    Update { chunk_id: i64, graph_context: Option<String> },
    Clear { key: FileKey, seq_bound: i64 },
}

pub(crate) struct WorkspaceDriftStoreOutcome {
    pub(crate) removed_chunk_ids: Vec<i64>,
    pub(crate) context_mark_seq: Option<i64>,
}

/// The embeddings the vector index is built from (`(chunk_id, vector)` rows) paired with the
/// `embedding_generation` they were read at, as one consistent snapshot.
pub type EmbeddingsSnapshot = (i64, Vec<(i64, Vec<f32>)>);
pub(crate) type IndexEmbeddingSnapshot = (i64, Vec<(i64, Vec<f32>)>, usize);
type OverlayEmbeddingPublication<'a> = (&'a str, usize, &'a HashMap<String, Vec<f32>>);
const PROFILE_IDENTITY_PREFIX: &str = "profile-v1:";
const PROFILE_IDENTITY_KEY: &str = "embedding_profile_identity";
const PROFILE_DIMENSION_KEY: &str = "embedding_profile_dimension";
const PROFILE_NATIVE_WIDTH_KEY: &str = "embedding_profile_native_width";
const TOKEN_LAYOUT_CLAIM_KEY: &str = "token_layout_claim_v1";
const HAS_STORED_EMBEDDINGS_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM chunks WHERE embedding IS NOT NULL
    UNION ALL SELECT 1 FROM overlay_chunks WHERE embedding IS NOT NULL
    UNION ALL SELECT 1 FROM overlay_embedding_cache)";
const TOKEN_LAYOUT_VERSION: &str = "token-segments-v1";

/// One file prepared off-lock for an atomic workspace-root transition.
pub(crate) struct WorkspaceTransitionFile {
    pub(crate) key: FileKey,
    pub(crate) hash: Vec<u8>,
    pub(crate) chunks: Vec<Chunk>,
    pub(crate) graph_contexts: Vec<Option<String>>,
    pub(crate) source_spans: Vec<Option<SourceSpan>>,
}

/// Persistent mutation set for one workspace-root transition.
pub(crate) struct WorkspaceStoreTransition<'a> {
    /// Entire keyspaces whose binding changed. Cleaning by id also reaches negative state and
    /// persisted overlay rows that are deliberately absent from the positive carrier snapshot.
    pub(crate) changed_root_ids: &'a HashSet<String>,
    pub(crate) cleanup: &'a HashSet<FileKey>,
    pub(crate) upserts: &'a [WorkspaceTransitionFile],
    pub(crate) token_layout_claim: Option<&'a str>,
}

#[cfg(test)]
thread_local! {
    /// Fail after the transition has mutated its transaction but before the vector candidate is
    /// built, proving that dropping the transaction restores every persistent carrier.
    pub(crate) static FORCE_WORKSPACE_TRANSITION_VECTOR_ERROR: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };

    /// How many further opens must lose the bootstrap race. Each consumed attempt decrements it,
    /// so a test states the number of retries it wants rather than racing a real peer for them.
    pub(crate) static FORCE_BOOTSTRAP_RETRIES: std::cell::Cell<u32> =
        const { std::cell::Cell::new(0) };
}

/// Bumped whenever the embedding text composed by
/// `document::semantic_text_for_indexed_document` changes shape. Stored in the SQLite
/// `user_version` pragma; on mismatch the store clears file hashes so the next index
/// re-embeds everything, rather than mixing old- and new-format vectors in one space
/// (file-hash gating would otherwise keep stale-format embeddings indefinitely).
pub(crate) const EMBED_TEXT_VERSION: i64 = 1;

/// A vector read from the current file only after its stored profile, text layout, and
/// effective semantic payload have all been proven to match. Kept in memory for the
/// replacement transaction; this is not a durable cache.
#[derive(Debug, Clone)]
pub(crate) struct ReusableEmbedding {
    pub semantic_key: String,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone)]
pub(crate) struct ReusableEmbeddingSource {
    pub semantic_key: String,
    pub chunk_id: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct ReusableEmbeddingPlan {
    pub sources: Vec<Option<ReusableEmbeddingSource>>,
    /// True only when the same-file source had this exact payload but no vector. Used by
    /// transactional fallback so a cache hit clears the corresponding pending miss honestly.
    pub pending_slots: Vec<bool>,
    pub payload_misses: u64,
    pub pending_misses: u64,
}

pub(crate) struct ReusableEmbeddingHydration {
    pub candidates: Vec<Option<ReusableEmbedding>>,
    pub payload_misses: u64,
    pub blob_reads: usize,
}

/// The structural version of the SQLite schema, recorded in the `meta` table — the
/// search-index counterpart to the call graph's `graph_db::SCHEMA_VERSION`. Bump this
/// whenever a table's shape changes in a way the additive `ALTER TABLE` migrations in
/// [`Store::init_schema`] cannot reconcile; on mismatch the derived cache is wiped and
/// rebuilt. Distinct from [`EMBED_TEXT_VERSION`], which only forces a soft re-embed and
/// leaves the schema intact. A pre-versioning database (no `meta` row) is treated as
/// already current — the additive migrations keep it compatible — so upgrading does not
/// trigger a needless full re-index.
const SCHEMA_VERSION: i64 = 2;
const SQLITE_IOERR_FSTAT: i32 = 1802;

/// How long an unfenced open lets SQLite wait out a contended write before giving up.
pub(crate) const DEFAULT_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The same budget for an open that runs under an ownership fence: long enough to ride out the
/// ordinary WAL handover, short enough that one admission is not a stall. The total wait is
/// unchanged — the caller's deadline spans many admissions, and it waits between them with the
/// fence released.
pub(crate) const FENCED_OPEN_BUSY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(100);

/// How phase C of a point refresh ended in SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PointCommit {
    Committed,
    /// The baseline moved since the batch was captured: nothing was written.
    VersionMoved,
    /// The writer lock stayed held past the budget: nothing was written.
    Busy,
}

#[cfg(test)]
thread_local! {
    /// Point-refresh SQL issued on this thread: `(transactions, selects, deletes)`.
    pub(crate) static POINT_SQL: std::cell::Cell<(usize, usize, usize)> =
        const { std::cell::Cell::new((0, 0, 0)) };
}

fn sqlite_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if matches!(
                failure.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

pub(crate) fn sqlite_bootstrap_retryable(error: &SearchError) -> bool {
    matches!(
        error,
        SearchError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
            if matches!(code.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
                // A peer creating the WAL files can briefly invalidate SQLite's file stat.
                || code.extended_code == SQLITE_IOERR_FSTAT
    )
}

// Best-effort diagnostics: a failed count must not change the existing write result.
fn observe_count(
    conn: &Connection,
    sql: &str,
    values: impl rusqlite::Params,
    total: &mut Option<u64>,
) {
    let count = conn
        .query_row(sql, values, |row| row.get::<_, i64>(0))
        .ok()
        .and_then(|n| u64::try_from(n).ok());
    *total = total.zip(count).map(|(a, b)| a.saturating_add(b));
}

fn token_layout_error() -> SearchError {
    SearchError::Index("token layout mismatch".to_owned())
}

fn validate_source_spans(
    spans: &[Option<SourceSpan>],
    expected_len: usize,
    require_complete: bool,
) -> Result<(), SearchError> {
    if spans.is_empty() && !require_complete {
        return Ok(());
    }
    if spans.len() != expected_len || (require_complete && spans.iter().any(Option::is_none)) {
        return Err(token_layout_error());
    }
    for span in spans.iter().flatten() {
        if span.byte_start > span.byte_end
            || span.parent_byte_start > span.parent_byte_end
            || span.byte_start < span.parent_byte_start
            || span.byte_end > span.parent_byte_end
            || span.part_count == 0
            || span.part_index == 0
            || span.part_index > span.part_count
        {
            return Err(token_layout_error());
        }
    }
    Ok(())
}

fn validate_source_spans_for_chunks(
    spans: &[Option<SourceSpan>],
    chunks: &[Chunk],
    require_complete: bool,
) -> Result<(), SearchError> {
    validate_source_spans(spans, chunks.len(), require_complete)?;
    for (span, chunk) in spans.iter().zip(chunks) {
        if span.as_ref().is_some_and(|span| {
            span.parent_symbol.is_empty() && chunk.kind != code_chunk::ChunkKind::ModuleHeader
        }) {
            return Err(token_layout_error());
        }
    }
    Ok(())
}

fn validate_source_span_kind(span: &SourceSpan, chunk_kind: &str) -> Result<(), SearchError> {
    validate_source_spans(&[Some(span.clone())], 1, true)?;
    if span.parent_symbol.is_empty() && chunk_kind != "header" {
        return Err(token_layout_error());
    }
    Ok(())
}

fn insert_source_span(
    conn: &Connection,
    table: &str,
    chunk_id: i64,
    span: &SourceSpan,
) -> Result<(), SearchError> {
    let sql = format!(
        "INSERT INTO {table} (chunk_id, byte_start, byte_end, parent_byte_start, parent_byte_end, part_index, part_count, parent_symbol) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
    );
    conn.execute(
        &sql,
        params![
            chunk_id,
            span.byte_start,
            span.byte_end,
            span.parent_byte_start,
            span.parent_byte_end,
            span.part_index,
            span.part_count,
            span.parent_symbol,
        ],
    )?;
    Ok(())
}

fn source_span_from_row(
    row: &rusqlite::Row<'_>,
    start: usize,
) -> rusqlite::Result<Option<SourceSpan>> {
    use rusqlite::types::ValueRef;
    // A value that does not fit its field is damage of the same kind as a missing one; reading
    // it through the typed accessor would fail the whole row and the lexical hit with it.
    let number = |offset: usize| -> rusqlite::Result<Option<u32>> {
        Ok(match row.get_ref(start + offset)? {
            ValueRef::Integer(value) => u32::try_from(value).ok(),
            _ => None,
        })
    };
    let parent_symbol = match row.get_ref(start)? {
        ValueRef::Text(text) => std::str::from_utf8(text).ok().map(str::to_owned),
        _ => None,
    };
    let byte_start = number(1)?;
    let byte_end = number(2)?;
    let parent_byte_start = number(3)?;
    let parent_byte_end = number(4)?;
    let part_index = number(5)?;
    let part_count = number(6)?;
    match (
        parent_symbol,
        byte_start,
        byte_end,
        parent_byte_start,
        parent_byte_end,
        part_index,
        part_count,
    ) {
        (
            Some(parent_symbol),
            Some(byte_start),
            Some(byte_end),
            Some(parent_byte_start),
            Some(parent_byte_end),
            Some(part_index),
            Some(part_count),
        ) => Ok(Some(SourceSpan {
            parent_symbol,
            byte_start,
            byte_end,
            parent_byte_start,
            parent_byte_end,
            part_index,
            part_count,
        })),
        (None, None, None, None, None, None, None) => Ok(None),
        // Token-profile consumers validate the complete companion set before these readers run.
        // A lexical-only reader can still serve the preserved chunk even if optional metadata is
        // damaged or partial.
        _ => Ok(None),
    }
}

fn validate_complete_source_provenance(conn: &Connection) -> Result<(), SearchError> {
    // Reference documentation is stored as flat chunks without source spans; the
    // token-layout claim governs the tokenized `code` chunks (and code overlays).
    for (code_only, chunks, spans) in [
        (true, "chunks", "chunk_source_spans"),
        (false, "overlay_chunks", "overlay_chunk_source_spans"),
    ] {
        let count_sql = if code_only {
            format!(
                "SELECT (SELECT COUNT(*) FROM chunks c JOIN files f ON f.id = c.file_id WHERE f.collection = 'code'), (SELECT COUNT(*) FROM {spans} s JOIN {chunks} c ON c.id = s.chunk_id JOIN files f ON f.id = c.file_id WHERE f.collection = 'code')"
            )
        } else {
            format!("SELECT (SELECT COUNT(*) FROM {chunks}), (SELECT COUNT(*) FROM {spans})")
        };
        let (chunk_count, span_count): (i64, i64) =
            conn.query_row(&count_sql, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        if chunk_count != span_count {
            return Err(token_layout_error());
        }
        let sql = if code_only {
            format!(
                "SELECT s.byte_start, s.byte_end, s.parent_byte_start, s.parent_byte_end, s.part_index, s.part_count, s.parent_symbol, c.file_id, c.kind FROM {spans} s JOIN {chunks} c ON c.id = s.chunk_id JOIN files f ON f.id = c.file_id WHERE f.collection = 'code' ORDER BY c.file_id, s.parent_symbol, s.parent_byte_start, s.parent_byte_end, s.part_index"
            )
        } else {
            format!(
                "SELECT s.byte_start, s.byte_end, s.parent_byte_start, s.parent_byte_end, s.part_index, s.part_count, s.parent_symbol, c.file_id, c.kind FROM {spans} s JOIN {chunks} c ON c.id = s.chunk_id ORDER BY c.file_id, s.parent_symbol, s.parent_byte_start, s.parent_byte_end, s.part_index"
            )
        };
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        type ParentKey = (i64, String, u32, u32);
        type PartOrdinals = (u32, HashSet<u32>);
        let mut groups: HashMap<ParentKey, PartOrdinals> = HashMap::new();
        let mut joined_count = 0i64;
        while let Some(row) = rows.next()? {
            joined_count += 1;
            let span = SourceSpan {
                byte_start: row.get(0)?,
                byte_end: row.get(1)?,
                parent_byte_start: row.get(2)?,
                parent_byte_end: row.get(3)?,
                part_index: row.get(4)?,
                part_count: row.get(5)?,
                parent_symbol: row.get(6)?,
            };
            let file_id: i64 = row.get(7)?;
            let chunk_kind: String = row.get(8)?;
            validate_source_span_kind(&span, &chunk_kind)?;
            let key = (file_id, span.parent_symbol, span.parent_byte_start, span.parent_byte_end);
            let entry = groups.entry(key).or_insert_with(|| (span.part_count, HashSet::new()));
            if entry.0 != span.part_count || !entry.1.insert(span.part_index) {
                return Err(token_layout_error());
            }
        }
        if joined_count != span_count
            || groups.values().any(|(count, indices)| {
                indices.len() != *count as usize
                    || !(1..=*count).all(|index| indices.contains(&index))
            })
        {
            return Err(token_layout_error());
        }
    }
    Ok(())
}

impl Store {
    /// Pin or validate the opt-in source-part layout before callers load or publish snapshots.
    /// A first claim is accepted only for an empty lexical store; existing rows need complete
    /// matching provenance and an already matching claim.
    pub fn ensure_token_layout_claim(
        &self,
        layout_version: &str,
        claim: &str,
    ) -> Result<(), SearchError> {
        if layout_version != TOKEN_LAYOUT_VERSION || claim.is_empty() {
            return Err(token_layout_error());
        }
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::check_token_layout_claim(&tx, Some(claim), &[])?;
        validate_complete_source_provenance(&tx)?;
        tx.commit()?;
        Ok(())
    }

    pub fn open(path: &Path) -> Result<Self, SearchError> {
        crate::lifecycle::startup_snapshot(path, "store");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            match Self::open_once(path) {
                Err(error)
                    if sqlite_bootstrap_retryable(&error)
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                result => return result,
            }
        }
    }

    fn open_once(path: &Path) -> Result<Self, SearchError> {
        let store = Self::prepare_open(path)?;
        let mut checkpoint = || ControlFlow::Continue(());
        match store.finish_open_checkpointed(&mut checkpoint)? {
            ControlFlow::Continue(()) => Ok(store),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    /// Open the connection and apply connection-local pragmas without changing schema rows.
    pub(crate) fn prepare_open(path: &Path) -> Result<Self, SearchError> {
        Self::prepare_open_with_busy_timeout(path, DEFAULT_BUSY_TIMEOUT)
    }

    /// The same open with an explicit contention budget.
    ///
    /// A caller that opens under an ownership fence must pass a SHORT one. The budget set here
    /// governs the whole connection, and [`Self::finish_open_checkpointed`] goes on to take a
    /// writer reservation in [`Self::migrate_structural_schema`] — a wait SQLite serves inside
    /// that call. Under the fence such a wait is an interprocess lock and the lease's lifecycle
    /// mutex held for its whole length, which is how a shutdown ends up queued behind a peer's
    /// bootstrap. A fenced caller keeps its own deadline across attempts and waits between them
    /// with the fence released, so the budget belongs to the retry and not to one admission.
    pub(crate) fn prepare_open_with_busy_timeout(
        path: &Path,
        busy_timeout: std::time::Duration,
    ) -> Result<Self, SearchError> {
        #[cfg(test)]
        if FORCE_BOOTSTRAP_RETRIES.with(|left| {
            let remaining = left.get();
            left.set(remaining.saturating_sub(1));
            remaining > 0
        }) {
            return Err(SearchError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(SQLITE_IOERR_FSTAT),
                Some("forced bootstrap race".to_owned()),
            )));
        }
        let conn = Connection::open(path)?;
        // Set this before `journal_mode=WAL`: on a brand-new shared cache, changing journal
        // mode is itself the first contended write and must wait for the peer bootstrap.
        conn.busy_timeout(busy_timeout)?;
        let store = Self {
            conn,
            path: path.to_path_buf(),
            startup_context_pending: AtomicBool::new(true),
            mark_seq: Arc::new(AtomicI64::new(0)),
            observed_clears: Arc::new(AtomicU64::new(0)),
            clear_observer_enabled: AtomicBool::new(false),
        };
        store.apply_pragmas()?;
        Ok(store)
    }

    /// Shorten this connection's contention budget, for a test that holds the writer itself
    /// and has steps of its own to take meanwhile: under the default budget each of them would
    /// wait the whole budget out before carrying on. It lasts until the connection's next point
    /// commit or fenced open, which put the operational budget back.
    #[cfg(any(test, feature = "test-seams"))]
    pub fn set_busy_timeout_for_test(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), SearchError> {
        self.conn.busy_timeout(timeout)?;
        Ok(())
    }

    /// Put the connection back on the operational contention budget.
    ///
    /// The short budget a fenced open runs under belongs to that open alone: it exists so one
    /// admission cannot sit under the ownership fence waiting for a peer's bootstrap. The store
    /// that open produces then lives for the whole daemon and shares its database with the
    /// background embedding pass, which holds the WAL writer for far longer than the admission
    /// budget — a live write that gave up after it would return `SQLITE_BUSY` where it used to
    /// wait and succeed.
    pub(crate) fn restore_operational_busy_timeout(&self) -> Result<(), SearchError> {
        self.conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        Ok(())
    }

    pub(crate) fn finish_open_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if self.migrate_root_keyed_tables_checkpointed(checkpoint)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        self.migrate_structural_schema()?;
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        if self.migrate_embed_text_version_checkpointed(checkpoint)?.is_break() {
            return Ok(ControlFlow::Break(()));
        }
        self.seed_mark_seq()?;
        Ok(ControlFlow::Continue(()))
    }

    /// The database file this store was opened from — the anchor for the sibling persisted
    /// vector-index files (see [`crate::vector_persist`]).
    pub fn db_path(&self) -> &Path {
        &self.path
    }

    /// Connection-level pragmas. Set outside any transaction — `journal_mode` is a no-op
    /// inside one — so the WAL mode that makes [`Self::migrate_structural_schema`]
    /// crash-atomic is actually in force before that transaction runs.
    ///
    /// `busy_timeout` matters once two connections write the same database: the
    /// background embedding pass opens its own connection (WAL: many readers, one
    /// writer) while the overlay watcher keeps writing through the live engine. Without
    /// a timeout a writer that finds the WAL lock held returns `SQLITE_BUSY`
    /// immediately; with it SQLite retries internally for the configured window.
    /// Open an EXISTING store without migrating anything: pragmas only, schema version
    /// validated, mismatch is an error. For a standalone pass that may run while another
    /// daemon owns the workspace — the migrating [`Self::open`] could wipe and recreate the
    /// owner's tables on a version mismatch, and a pass has no business doing either.
    /// `seed_mark_seq` still runs: it only raises the in-memory counter floor.
    pub fn open_existing(path: &Path) -> Result<Self, SearchError> {
        crate::lifecycle::startup_snapshot(path, "existing_store");
        // No CREATE flag: the default open would materialize an empty file for a missing
        // path — a side effect the "existing" contract (and the ownership discipline of the
        // standalone pass) forbids.
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let store = Self {
            conn,
            path: path.to_path_buf(),
            startup_context_pending: AtomicBool::new(true),
            mark_seq: Arc::new(AtomicI64::new(0)),
            observed_clears: Arc::new(AtomicU64::new(0)),
            clear_observer_enabled: AtomicBool::new(false),
        };
        store.apply_pragmas()?;
        let stored: Option<String> = store
            .conn
            .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |row| row.get(0))
            .optional()?;
        match stored.and_then(|value| value.parse::<i64>().ok()) {
            Some(version) if version == SCHEMA_VERSION => {}
            other => {
                return Err(SearchError::Index(format!(
                    "store schema mismatch: found {other:?}, need {SCHEMA_VERSION}; \
                     a migrating open must do this"
                )));
            }
        }
        store.seed_mark_seq()?;
        Ok(store)
    }

    fn register_clear_observer(&self) {
        let observed = Arc::clone(&self.observed_clears);
        let enabled = self
            .conn
            .create_scalar_function(
                "bsl_observe_clear",
                1,
                rusqlite::functions::FunctionFlags::SQLITE_UTF8,
                move |context| {
                    if matches!(context.get_raw(0), rusqlite::types::ValueRef::Integer(1)) {
                        observed.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(rusqlite::types::Null)
                },
            )
            .is_ok();
        self.clear_observer_enabled.store(enabled, Ordering::Relaxed);
    }

    fn apply_pragmas(&self) -> Result<(), SearchError> {
        self.register_clear_observer();
        self.conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;",
        )?;
        Ok(())
    }

    #[cfg(test)]
    pub fn in_memory() -> Result<Self, SearchError> {
        let conn = Connection::open_in_memory()?;
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        let store = Self {
            conn,
            path: PathBuf::from(":memory:"),
            startup_context_pending: AtomicBool::new(true),
            mark_seq: Arc::new(AtomicI64::new(0)),
            observed_clears: Arc::new(AtomicU64::new(0)),
            clear_observer_enabled: AtomicBool::new(false),
        };
        store.apply_pragmas()?;
        let mut checkpoint = || ControlFlow::Continue(());
        assert!(store.finish_open_checkpointed(&mut checkpoint)?.is_continue());
        Ok(store)
    }

    /// A connection for reading alone, for a caller that prepares work off every lock: no
    /// schema step, no pragma write, nothing that would take the writer.
    pub fn open_reader(path: &Path) -> Result<Self, SearchError> {
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        Ok(Self {
            conn,
            path: path.to_path_buf(),
            mark_seq: Arc::new(AtomicI64::new(0)),
            observed_clears: Arc::new(AtomicU64::new(0)),
            clear_observer_enabled: AtomicBool::new(false),
            startup_context_pending: AtomicBool::new(true),
        })
    }
}

#[derive(Debug, Clone)]
pub struct TextSearchResult {
    pub chunk_id: i64,
    pub rank: f64,
}

/// The identity of a row whose first two selected columns are `root_id, path`.
/// Every listing query selects them in that order so the key is read the same
/// way everywhere.
fn file_key_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileKey> {
    Ok(FileKey::new(row.get::<_, String>(0)?, row.get::<_, String>(1)?))
}

#[derive(Debug, Clone)]
pub struct ChunkInfo {
    pub root_id: String,
    pub file_path: String,
    pub collection: String,
    pub kind: String,
    pub symbol_name: String,
    pub line_start: u32,
    pub line_end: u32,
    pub text: String,
    pub annotations: Option<String>,
    pub is_export: bool,
    pub source_span: Option<SourceSpan>,
}

#[derive(Debug, Clone)]
pub struct BaselineManifestRecord {
    pub snapshot_id: String,
    pub fingerprint: Option<String>,
    pub manifest_files: usize,
    pub fetched_at: String,
}

#[derive(Debug, Clone)]
pub struct PersistedFingerprint {
    pub file_size: u64,
    pub file_mtime_secs: i64,
    pub file_mtime_nanos: u32,
    pub content_fingerprint: String,
    /// The physical spelling of the file the row was verified against. An empty string is a row
    /// from before the column existed: it must NOT count as a match — the gate re-reads and the
    /// re-save writes the spelling, so old rows heal themselves.
    pub canonical: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace_roots::{FileKey, CONFIGURATION_ROOT_ID};
    use code_chunk::{Chunk, ChunkKind};

    /// The fingerprint half of a lexical publication takes the host's checkpoint at the batch
    /// step every other store transaction uses — never once per row. The checkpoint is an
    /// ownership round-trip (flock + lease read + stamp), so a per-row call would multiply the
    /// boot's lease I/O by the number of files.
    #[test]
    fn fingerprint_publication_takes_its_checkpoint_at_the_batch_step() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let store = Store::open(&dir.path().join("search.db")).unwrap();
        let rows = crate::engine::WORKSPACE_APPLY_BATCH_ROWS * 10 + 17;
        let entries: std::collections::HashMap<FileKey, PersistedFingerprint> = (0..rows)
            .map(|index| {
                let path = format!("Module{index}.bsl");
                (
                    FileKey::configuration(&path),
                    PersistedFingerprint {
                        file_size: 1,
                        file_mtime_secs: 0,
                        file_mtime_nanos: 0,
                        content_fingerprint: format!("fp{index}"),
                        canonical: path,
                    },
                )
            })
            .collect();
        let mut calls = 0usize;
        let mut checkpoint = || {
            calls += 1;
            std::ops::ControlFlow::Continue(())
        };
        let outcome = store.apply_overlay_fingerprint_publication_checkpointed(
            "snap",
            &entries,
            &mut checkpoint,
        );
        assert!(matches!(outcome, Ok(std::ops::ControlFlow::Continue(()))));
        assert!(
            calls <= rows / crate::engine::WORKSPACE_APPLY_BATCH_ROWS + 3,
            "the checkpoint must be taken at the batch step, took {calls} for {rows} rows"
        );
        assert_eq!(store.load_overlay_fingerprint_cache("snap").unwrap().unwrap().len(), rows);
    }

    /// The `canonical` column lands via an in-place ALTER, not via the version-bump wipe: rows
    /// written before the column keep living (in the altered table AND in its neighbours), and
    /// the grafted column arrives empty. Dropping the column emulates a database of the release
    /// before it — "column present and working" alone would not tell the ALTER from a wipe that
    /// recreated everything.
    #[test]
    fn the_canonical_column_is_added_in_place_without_wiping() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        {
            let store = Store::open(&db_path).unwrap();
            store.upsert_file(CONFIGURATION_ROOT_ID, "Neighbour.bsl", b"hash", "code").unwrap();
            store
                .save_overlay_fingerprint_cache(
                    "snap",
                    &std::collections::HashMap::from([(
                        FileKey::configuration("Cached.bsl"),
                        PersistedFingerprint {
                            file_size: 7,
                            file_mtime_secs: 1,
                            file_mtime_nanos: 2,
                            content_fingerprint: "fp".to_owned(),
                            canonical: "/spelled".to_owned(),
                        },
                    )]),
                )
                .unwrap();
        }
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute("ALTER TABLE overlay_fingerprint_cache DROP COLUMN canonical", [])
                .unwrap();
        }

        let store = Store::open(&db_path).unwrap();
        let rows = store.load_overlay_fingerprint_cache("snap").unwrap().unwrap_or_default();
        let row = rows.get(&FileKey::configuration("Cached.bsl")).expect("the row survived");
        assert_eq!(
            (row.file_size, row.canonical.as_str()),
            (7, ""),
            "data intact, the grafted column arrives empty"
        );
        assert_eq!(
            store.all_files_in_collection("code").unwrap().len(),
            1,
            "the neighbouring table survived too"
        );
    }

    /// The replace-save is one transaction: an INSERT that fails mid-way must leave the table
    /// in its ORIGINAL state — a committed DELETE with partial inserts would mean `Err` no
    /// longer implies "nothing changed on disk", and the survivors would tell a half-story.
    #[test]
    fn a_failed_replace_save_leaves_the_table_untouched() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");
        let store = Store::open(&db_path).unwrap();
        let row = |fp: &str| PersistedFingerprint {
            file_size: 1,
            file_mtime_secs: 1,
            file_mtime_nanos: 0,
            content_fingerprint: fp.to_owned(),
            canonical: String::new(),
        };
        store
            .save_overlay_fingerprint_cache(
                "snap",
                &std::collections::HashMap::from([(FileKey::configuration("Old.bsl"), row("old"))]),
            )
            .unwrap();

        let saboteur = Connection::open(&db_path).unwrap();
        saboteur
            .execute_batch(
                "CREATE TRIGGER deny_b_insert BEFORE INSERT ON overlay_fingerprint_cache \
                 WHEN NEW.path = 'B.bsl' BEGIN SELECT RAISE(FAIL, 'deny'); END;",
            )
            .unwrap();
        let result = store.save_overlay_fingerprint_cache(
            "snap",
            &std::collections::HashMap::from([
                (FileKey::configuration("A.bsl"), row("a")),
                (FileKey::configuration("B.bsl"), row("b")),
            ]),
        );
        assert!(result.is_err(), "the denied insert surfaces as an error");
        let rows = store.load_overlay_fingerprint_cache("snap").unwrap().unwrap_or_default();
        assert_eq!(rows.len(), 1, "the original table survived intact");
        assert!(rows.contains_key(&FileKey::configuration("Old.bsl")));
    }

    /// `open_existing` opens EXISTING stores only: a missing path is an error and no empty
    /// file is materialized — the standalone pass has no business creating shared state.
    #[test]
    fn open_existing_does_not_create_a_missing_db() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        assert!(Store::open_existing(&path).is_err());
        assert!(!path.exists(), "the refusal must leave no file behind");
    }

    #[test]
    fn embedding_snapshot_is_read_only_while_peer_holds_writer_reservation() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("snapshot.db");
        let store = Store::open(&path).unwrap();
        let generation = store.embedding_generation().unwrap();
        let reader = Store::open_reader(&path).unwrap();
        let peer = rusqlite::Connection::open(&path).unwrap();
        peer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let (observed, vectors, stored) = reader.load_index_embedding_snapshot(4).unwrap();
        assert_eq!((observed, vectors.len(), stored), (generation, 0, 0));
        peer.execute_batch("ROLLBACK").unwrap();
    }

    /// A store in the shape the release before composite keys wrote, built with
    /// raw SQL on purpose.
    ///
    /// A fixture assembled by today's `create_schema` would stop modelling the
    /// old state the moment the schema changes, and would then keep passing
    /// without the migration ever running. This one is frozen: it is what is
    /// actually on disk in front of an upgrading user.
    ///
    /// Ids are deliberately sparse and out of order — a rebuild that renumbers
    /// rows would still satisfy a row count.
    fn write_pre_root_id_store(path: &std::path::Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
            INSERT INTO meta (key, value) VALUES ('schema_version', '1');
            INSERT INTO meta (key, value) VALUES ('embedding_generation', '17');

            CREATE TABLE files (
                id         INTEGER PRIMARY KEY,
                path       TEXT    NOT NULL UNIQUE,
                hash       BLOB    NOT NULL,
                indexed_at INTEGER NOT NULL,
                collection TEXT    NOT NULL DEFAULT 'code'
            );
            CREATE TABLE chunks (
                id          INTEGER PRIMARY KEY,
                file_id     INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
                kind        TEXT    NOT NULL,
                symbol_name TEXT    NOT NULL,
                is_export   INTEGER NOT NULL DEFAULT 0,
                annotations TEXT,
                line_start  INTEGER NOT NULL,
                line_end    INTEGER NOT NULL,
                text        TEXT    NOT NULL,
                embedding   BLOB,
                graph_context TEXT
            );
            CREATE INDEX idx_chunks_file ON chunks(file_id);
            CREATE VIRTUAL TABLE chunks_fts USING fts5(symbol_name, text, tokenize='unicode61');

            CREATE TABLE baseline_manifest (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                snapshot_id TEXT NOT NULL,
                fingerprint TEXT,
                manifest_files INTEGER NOT NULL DEFAULT 0,
                fetched_at TEXT NOT NULL
            );
            CREATE TABLE baseline_manifest_files (
                collection       TEXT NOT NULL DEFAULT 'code',
                path             TEXT NOT NULL,
                file_fingerprint TEXT NOT NULL,
                PRIMARY KEY (collection, path)
            );
            CREATE TABLE overlay_tombstones (
                path       TEXT NOT NULL UNIQUE,
                collection TEXT NOT NULL DEFAULT 'code',
                deleted_at TEXT NOT NULL
            );
            CREATE TABLE overlay_files (
                id         INTEGER PRIMARY KEY,
                path       TEXT    NOT NULL UNIQUE,
                hash       BLOB    NOT NULL,
                indexed_at INTEGER NOT NULL,
                collection TEXT    NOT NULL DEFAULT 'code'
            );
            CREATE TABLE overlay_chunks (
                id          INTEGER PRIMARY KEY,
                file_id     INTEGER NOT NULL REFERENCES overlay_files(id) ON DELETE CASCADE,
                kind        TEXT    NOT NULL,
                symbol_name TEXT    NOT NULL,
                is_export   INTEGER NOT NULL DEFAULT 0,
                annotations TEXT,
                line_start  INTEGER NOT NULL,
                line_end    INTEGER NOT NULL,
                text        TEXT    NOT NULL,
                embedding   BLOB
            );
            CREATE INDEX idx_overlay_chunks_file ON overlay_chunks(file_id);
            CREATE VIRTUAL TABLE overlay_chunks_fts USING fts5(symbol_name, text, tokenize='unicode61');

            CREATE TABLE overlay_fingerprint_cache (
                path                 TEXT NOT NULL PRIMARY KEY,
                collection           TEXT NOT NULL DEFAULT 'code',
                file_size            INTEGER NOT NULL,
                file_mtime_secs      INTEGER NOT NULL,
                file_mtime_nanos     INTEGER NOT NULL,
                content_fingerprint  TEXT NOT NULL,
                manifest_snapshot_id TEXT NOT NULL
            );
            CREATE TABLE overlay_embedding_cache (
                embedding_key TEXT NOT NULL PRIMARY KEY,
                model_id      TEXT NOT NULL,
                dimension     INTEGER NOT NULL,
                embedding     BLOB NOT NULL
            );
            CREATE TABLE context_dirty (
                path       TEXT    NOT NULL,
                collection TEXT    NOT NULL DEFAULT 'code',
                marked_at  INTEGER NOT NULL,
                seq        INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (path, collection)
            ) WITHOUT ROWID;

            INSERT INTO files (id, path, hash, indexed_at, collection)
                VALUES (7, 'CommonModules/A/Ext/Module.bsl', x'0a', 100, 'code'),
                       (9, 'CommonModules/B/Ext/Module.bsl', x'0b', 100, 'code');
            INSERT INTO chunks (id, file_id, kind, symbol_name, line_start, line_end, text, embedding)
                VALUES (21, 7, 'procedure', 'ПерваяПроцедура', 1, 2, 'Процедура ПерваяПроцедура()', x'cafe'),
                       (23, 9, 'procedure', 'ВтораяПроцедура', 1, 2, 'Процедура ВтораяПроцедура()', x'beef');
            INSERT INTO chunks_fts (rowid, symbol_name, text)
                VALUES (21, 'ПерваяПроцедура', 'Процедура ПерваяПроцедура()'),
                       (23, 'ВтораяПроцедура', 'Процедура ВтораяПроцедура()');

            INSERT INTO baseline_manifest_files (collection, path, file_fingerprint)
                VALUES ('code', 'CommonModules/A/Ext/Module.bsl', 'fp-a');
            INSERT INTO overlay_tombstones (path, collection, deleted_at)
                VALUES ('CommonModules/C/Ext/Module.bsl', 'code', '2026-01-01');
            INSERT INTO overlay_files (id, path, hash, indexed_at, collection)
                VALUES (31, 'CommonModules/D/Ext/Module.bsl', x'0d', 100, 'code');
            INSERT INTO overlay_chunks (id, file_id, kind, symbol_name, line_start, line_end, text)
                VALUES (41, 31, 'procedure', 'ЧетвёртаяПроцедура', 1, 2, 'Процедура ЧетвёртаяПроцедура()');
            INSERT INTO overlay_fingerprint_cache
                    (path, collection, file_size, file_mtime_secs, file_mtime_nanos,
                     content_fingerprint, manifest_snapshot_id)
                VALUES ('CommonModules/A/Ext/Module.bsl', 'code', 10, 1, 2, 'fp-a', 'snap-1');
            INSERT INTO context_dirty (path, collection, marked_at, seq)
                VALUES ('CommonModules/B/Ext/Module.bsl', 'code', 5, 3);
            ",
        )
        .unwrap();
    }

    /// Rows of a table, as `(root_id, path)` pairs, ordered.
    fn keys_of(store: &Store, table: &str) -> Vec<(String, String)> {
        let mut stmt = store
            .conn
            .prepare(&format!("SELECT root_id, path FROM {table} ORDER BY path"))
            .unwrap();
        let rows = stmt
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .unwrap();
        rows.collect::<Result<Vec<_>, _>>().unwrap()
    }

    #[test]
    fn a_store_written_before_root_ids_keeps_every_row_and_id() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);

        let store = Store::open(&path).unwrap();

        // Ids, not counts: a rebuild that renumbered rows would orphan every
        // child row while leaving the counts untouched.
        assert_eq!(
            keys_of(&store, "files"),
            vec![
                (String::new(), "CommonModules/A/Ext/Module.bsl".to_owned()),
                (String::new(), "CommonModules/B/Ext/Module.bsl".to_owned()),
            ],
            "configuration rows keep their meaning under the reserved empty root id"
        );
        let joined: Vec<(i64, String)> = store
            .conn
            .prepare(
                "SELECT c.id, f.path FROM chunks c JOIN files f ON f.id = c.file_id ORDER BY c.id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            joined,
            vec![
                (21, "CommonModules/A/Ext/Module.bsl".to_owned()),
                (23, "CommonModules/B/Ext/Module.bsl".to_owned()),
            ],
            "every chunk still finds its file"
        );
        let overlay_joined: Vec<(i64, String)> = store
            .conn
            .prepare(
                "SELECT c.id, f.path FROM overlay_chunks c
                 JOIN overlay_files f ON f.id = c.file_id ORDER BY c.id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            overlay_joined,
            vec![(41, "CommonModules/D/Ext/Module.bsl".to_owned())],
            "overlay chunks still find their file too — the overlay parent is rebuilt as well"
        );

        assert_eq!(store.embedding_generation().unwrap(), 17, "the vector generation is preserved");
    }

    /// The removed carrier does not survive an upgrade: nothing ever read it, and the promise
    /// it was written for is delivered by the overlay's hidings, so the table is dropped on
    /// open rather than left to mislead whoever reads the schema next and to cost a write per
    /// removal for ever (github#233).
    #[test]
    fn an_upgraded_store_drops_the_dead_tombstone_carrier() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);

        let before = Connection::open(&path).unwrap();
        let carried: Option<i64> = before
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'overlay_tombstones'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        drop(before);
        assert_eq!(
            carried,
            Some(1),
            "the fixture has to carry the dead table, or the drop below proves nothing",
        );

        let _store = Store::open(&path).unwrap();
        let after = Connection::open(&path).unwrap();
        let left: Option<i64> = after
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'overlay_tombstones'",
                [],
                |row| row.get(0),
            )
            .optional()
            .unwrap();
        assert_eq!(left, None, "an upgraded store must not keep a carrier nothing reads");
    }

    /// The journal maps a spelling to the key it was last attributed to; re-recording a
    /// spelling replaces the record — the lifetime rule: a link replaced by a regular file
    /// moves its spelling while the old key, whose file still lives, keeps its own record
    /// (github#192).
    #[test]
    fn recorded_spellings_follow_the_key_they_were_last_attributed_to() {
        let store = Store::in_memory().unwrap();
        let link = "/ws/cf/ExtLink/Module.bsl";
        let target = FileKey::new("ext", "Module.bsl");
        assert!(store.path_spelling_key(link, "code").unwrap().is_none());

        store.record_path_spelling(link, &target, "code").unwrap();
        assert_eq!(store.path_spelling_key(link, "code").unwrap(), Some(target.clone()));

        let own = FileKey::configuration("ExtLink/Module.bsl");
        store.record_path_spelling(link, &own, "code").unwrap();
        assert_eq!(store.path_spelling_key(link, "code").unwrap(), Some(own));
        assert_eq!(
            store.path_spelling_key("/ws/ext/Module.bsl", "code").unwrap(),
            None,
            "the old key, if its file still lives, keeps its own record under its own spelling",
        );
    }

    /// The directory answer covers strict descendants by whole component — `Dir.bak` is not
    /// inside `Dir` — and a spelling reached twice in one batch keeps the LAST key
    /// (github#192).
    #[test]
    fn the_journal_covers_descendants_and_batch_duplicates() {
        let store = Store::in_memory().unwrap();
        let spelling = |rel: &str| {
            rel.split('/').fold(std::path::PathBuf::new(), |path, part| path.join(part))
        };
        let dir = spelling("ws/Dir");
        let a_spelling = spelling("ws/Dir/A.bsl");
        let b_spelling = spelling("ws/Dir/Sub/B.bsl");
        let sibling = spelling("ws/Dir.bak/C.bsl");
        let twice = spelling("ws/Twice.bsl");
        let first = FileKey::configuration("Dir/A.bsl");
        let second = FileKey::new("ext", "Sub/B.bsl");
        store
            .record_path_spellings(
                "code",
                &[
                    (a_spelling.to_string_lossy().into_owned(), first.clone()),
                    (b_spelling.to_string_lossy().into_owned(), second.clone()),
                    (
                        sibling.to_string_lossy().into_owned(),
                        FileKey::configuration("Dir.bak/C.bsl"),
                    ),
                ],
            )
            .unwrap();

        assert_eq!(
            store.path_spelling_key(&a_spelling.to_string_lossy(), "code").unwrap(),
            Some(first.clone())
        );
        let mut under = store.path_spellings_under(&dir.to_string_lossy(), "code").unwrap();
        under.sort();
        let mut expected = vec![first, second.clone()];
        expected.sort();
        assert_eq!(under, expected, "only whole-component descendants belong to the directory");

        store
            .record_path_spellings(
                "code",
                &[
                    (twice.to_string_lossy().into_owned(), FileKey::configuration("Twice.bsl")),
                    (twice.to_string_lossy().into_owned(), second.clone()),
                ],
            )
            .unwrap();
        assert_eq!(
            store.path_spelling_key(&twice.to_string_lossy(), "code").unwrap(),
            Some(second)
        );
    }

    #[test]
    fn checkpointed_root_migration_rolls_back_at_64_rows() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);
        let conn = Connection::open(&path).unwrap();
        for id in 100..165 {
            conn.execute(
                "INSERT INTO files (id, path, hash, indexed_at, collection)
                 VALUES (?1, ?2, x'01', 100, 'code')",
                params![id, format!("Bulk/{id}.bsl")],
            )
            .unwrap();
        }
        drop(conn);

        let store = Store::prepare_open(&path).unwrap();
        assert!(store.finish_open_checkpointed(&mut || ControlFlow::Break(())).unwrap().is_break());
        assert!(Store::column_names(&store.conn, "files").iter().all(|name| name != "root_id"));
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM files", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            67
        );

        assert!(store
            .finish_open_checkpointed(&mut || ControlFlow::Continue(()))
            .unwrap()
            .is_continue());
        assert!(Store::column_names(&store.conn, "files").iter().any(|name| name == "root_id"));
    }

    #[test]
    fn checkpointed_fts_rebuild_rolls_back_and_retries() {
        let mut store = Store::in_memory().unwrap();
        for index in 0..=crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    &format!("M{index}.bsl"),
                    b"hash",
                    &[sample_chunk(&format!("P{index}"))],
                    None,
                )
                .unwrap();
        }
        store.conn.execute("DELETE FROM chunks_fts", []).unwrap();
        let mut checkpoints = 0;
        assert!(store
            .rebuild_fts_checkpointed(&mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap()
            .is_break());
        assert_eq!(store.fts_count().unwrap(), 0);
        assert!(store
            .rebuild_fts_checkpointed(&mut || ControlFlow::Continue(()))
            .unwrap()
            .is_continue());
        assert_eq!(store.fts_count().unwrap(), crate::engine::WORKSPACE_APPLY_BATCH_ROWS + 1);
    }

    #[test]
    fn checkpointed_workspace_clear_is_atomic() {
        let mut store = Store::in_memory().unwrap();
        for index in 0..=crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    &format!("M{index}.bsl"),
                    b"hash",
                    &[sample_chunk(&format!("P{index}"))],
                    None,
                )
                .unwrap();
        }
        let mut checkpoints = 0;
        assert!(store
            .clear_workspace_overlay_checkpointed("code", &mut || {
                checkpoints += 1;
                if checkpoints == 2 {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .unwrap()
            .is_break());
        assert_eq!(store.file_count().unwrap(), crate::engine::WORKSPACE_APPLY_BATCH_ROWS + 1);
        assert!(store
            .clear_workspace_overlay_checkpointed("code", &mut || ControlFlow::Continue(()))
            .unwrap()
            .is_continue());
        assert_eq!(store.file_count().unwrap(), 0);
        assert_eq!(store.fts_count().unwrap(), 0);
    }

    /// Rebuilding a parent table drops the foreign keys and triggers that hang
    /// off it. Row counts cannot see that: the damage only shows on the next
    /// delete, when orphans are left behind and the vector sidecar is never
    /// invalidated.
    #[test]
    fn the_migrated_store_keeps_its_cascades_and_generation_triggers() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);

        let store = Store::open(&path).unwrap();
        let generation_before = store.embedding_generation().unwrap();

        store.conn.execute("DELETE FROM files WHERE id = 7", []).unwrap();

        let orphans: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM chunks WHERE file_id = 7", [], |row| row.get(0))
            .unwrap();
        assert_eq!(orphans, 0, "deleting a file must still cascade onto its chunks");
        assert!(
            store.embedding_generation().unwrap() > generation_before,
            "deleting a file must still bump the vector generation"
        );

        store.conn.execute("DELETE FROM overlay_files WHERE id = 31", []).unwrap();
        let overlay_orphans: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM overlay_chunks WHERE file_id = 31", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(overlay_orphans, 0, "the overlay cascade survives the rebuild too");
    }

    /// Files and chunks surviving is not enough: search answers out of the FTS
    /// projection, and its auto-rebuild only fires on a completely empty index.
    /// A partially lost projection would leave every other invariant green and
    /// silently shrink the warm store's results.
    #[test]
    fn documents_indexed_before_the_migration_are_still_found() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);

        let store = Store::open(&path).unwrap();

        let hits = store.text_search("ПерваяПроцедура", 10, Some("code")).unwrap();
        assert_eq!(
            hits.iter().map(|hit| hit.chunk_id).collect::<Vec<_>>(),
            vec![21],
            "a document stored before the migration is still searchable"
        );
    }

    /// The point of the whole migration: the same relative path may now exist
    /// under several roots. Checked on every rebuilt table, because a leftover
    /// old constraint on any one of them blocks exactly one feature each.
    #[test]
    fn the_same_path_may_now_exist_under_two_roots() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);
        let store = Store::open(&path).unwrap();
        let taken = "CommonModules/A/Ext/Module.bsl";

        store
            .conn
            .execute(
                "INSERT INTO files (root_id, path, hash, indexed_at, collection)
                 VALUES ('cfe/one', ?1, x'0e', 100, 'code')",
                params![taken],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO baseline_manifest_files (root_id, collection, path, file_fingerprint)
                 VALUES ('cfe/one', 'code', ?1, 'fp')",
                params![taken],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO overlay_files (root_id, path, hash, indexed_at, collection)
                 VALUES ('cfe/one', 'CommonModules/D/Ext/Module.bsl', x'0f', 100, 'code')",
                [],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO overlay_fingerprint_cache
                        (root_id, path, collection, file_size, file_mtime_secs, file_mtime_nanos,
                         content_fingerprint, manifest_snapshot_id)
                 VALUES ('cfe/one', ?1, 'code', 10, 1, 2, 'fp', 'snap-1')",
                params![taken],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
                 VALUES ('cfe/one', 'CommonModules/B/Ext/Module.bsl', 'code', 5, 3)",
                [],
            )
            .unwrap();

        // Counted per path, not per table: the fixture does not hold the same
        // number of rows everywhere, and a total would pass on a table that
        // silently replaced its row instead of adding one.
        for (table, duplicated) in [
            ("files", taken),
            ("baseline_manifest_files", taken),
            ("overlay_files", "CommonModules/D/Ext/Module.bsl"),
            ("overlay_fingerprint_cache", taken),
            ("context_dirty", "CommonModules/B/Ext/Module.bsl"),
        ] {
            let rows: i64 = store
                .conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE path = ?1"),
                    params![duplicated],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(rows, 2, "{table} must hold one row per root for the same path");
        }
    }

    /// A fresh database takes the new shape through the ordinary create path,
    /// which the migration never touches: "the column is missing" is true of an
    /// absent table too, so the two cases have to be checked apart.
    #[test]
    fn a_fresh_store_is_created_with_root_ids() {
        let store = Store::in_memory().unwrap();

        for table in ROOT_KEYED_TABLES.iter().map(|table| table.name) {
            let has_root_id: bool = store
                .conn
                .prepare(&format!(
                    "SELECT 1 FROM pragma_table_info('{table}') WHERE name = 'root_id'"
                ))
                .unwrap()
                .query_row([], |_| Ok(true))
                .optional()
                .unwrap()
                .unwrap_or(false);
            assert!(has_root_id, "{table} must be created with a root_id");
        }
    }

    /// The upgrade must not go through the wipe path: on a real workspace that
    /// is hours of re-indexing and re-embedding, and the whole point of the
    /// default value is that rows are kept.
    #[test]
    fn the_upgrade_never_wipes_the_store() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        write_pre_root_id_store(&path);

        let store = Store::open(&path).unwrap();

        assert_eq!(store.file_count().unwrap(), 2);
        assert_eq!(store.chunk_count().unwrap(), 2);
        // Stamped forward, so a binary of the previous release rebuilds its
        // derived cache instead of failing on an upsert whose conflict target
        // no longer exists.
        assert_eq!(Store::stored_schema_version(&store.conn).unwrap(), Some(SCHEMA_VERSION));
    }

    fn sample_chunk(name: &str) -> Chunk {
        Chunk {
            kind: ChunkKind::Procedure,
            name: name.to_owned(),
            is_export: true,
            annotations: vec!["НаСервере".to_owned()],
            line_start: 0,
            line_end: 5,
            text: format!("Процедура {name}()\nКонецПроцедуры"),
        }
    }

    #[test]
    fn create_and_query() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test content");

        let file_id = store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("Тест")],
                None,
            )
            .unwrap();

        assert!(file_id > 0);
        assert_eq!(store.file_count().unwrap(), 1);
        assert_eq!(store.chunk_count().unwrap(), 1);
    }

    #[test]
    fn context_dirty_marks_are_recorded_cleared_and_do_not_touch_the_vector_generation() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"body");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "Owned.bsl",
                hash.as_bytes(),
                &[sample_chunk("П")],
                None,
            )
            .unwrap();
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "Other.bsl",
                hash.as_bytes(),
                &[sample_chunk("Д")],
                None,
            )
            .unwrap();

        let generation_before = store.embedding_generation().unwrap();

        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();
        assert_eq!(
            store.context_dirty_paths("code").unwrap(),
            HashSet::from([FileKey::configuration("Owned.bsl")]),
        );
        // The side table must not fire the chunk triggers, or every metadata edit would
        // invalidate the persisted vector index for a mark that changes no embedding.
        assert_eq!(
            store.embedding_generation().unwrap(),
            generation_before,
            "marking context-dirty leaves the vector generation untouched",
        );

        // A configuration-root edit marks every indexed file, all under ONE seq.
        let (marked, batch_seq) = store.mark_collection_context_dirty("code").unwrap();
        assert_eq!(marked, 2);
        assert!(batch_seq > 0, "the batch reports the shared mark seq it stamped");
        assert_eq!(store.context_dirty_paths("code").unwrap().len(), 2);

        store.clear_context_dirty("code", CONFIGURATION_ROOT_ID, "Owned.bsl").unwrap();
        assert_eq!(
            store.context_dirty_paths("code").unwrap(),
            HashSet::from([FileKey::configuration("Other.bsl")]),
        );
    }

    /// A topology re-render runs against a build that reflects the workspace up to its bound, so
    /// its batch is stamped AT that bound — and a file whose own drift landed later keeps the
    /// higher stamp it already carries. Stamping the batch above everything (a fresh seq) would
    /// overwrite that file's mark and then sweep it into the same bounded clear: the file would
    /// be re-rendered against a graph predating its change, and the mark that would have fixed
    /// it later would be gone.
    #[test]
    fn a_topology_batch_leaves_a_fresher_drift_mark_alone() {
        let mut store = Store::in_memory().unwrap();
        for path in ["Stable.bsl", "Drifted.bsl"] {
            store
                .reindex_file(CONFIGURATION_ROOT_ID, path, b"h", &[sample_chunk("П")], None)
                .unwrap();
        }

        // A build captured its bound here; then one file drifted, stamped ABOVE it.
        let build_start_seq = store.mark_seq_handle().load(Ordering::SeqCst);
        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Drifted.bsl").unwrap();

        let marked = store.mark_collection_context_dirty_at("code", build_start_seq).unwrap();
        assert_eq!(marked, 1, "only the file with no fresher mark is stamped by the batch");

        let batch = store.context_dirty_paths_bounded("code", build_start_seq).unwrap();
        assert!(
            batch.contains(&FileKey::configuration("Stable.bsl")),
            "the batch re-renders what the build reflects"
        );
        assert!(
            !batch.contains(&FileKey::configuration("Drifted.bsl")),
            "a drift the build does not reflect is not re-rendered against it",
        );

        store
            .clear_context_dirty_bounded(
                "code",
                CONFIGURATION_ROOT_ID,
                "Stable.bsl",
                build_start_seq,
            )
            .unwrap();
        store
            .clear_context_dirty_bounded(
                "code",
                CONFIGURATION_ROOT_ID,
                "Drifted.bsl",
                build_start_seq,
            )
            .unwrap();
        assert_eq!(
            store.context_dirty_paths("code").unwrap(),
            HashSet::from([FileKey::configuration("Drifted.bsl")]),
            "and its mark survives for the publish that will reflect it",
        );
    }

    /// The bounded consume is stamped per mark: a re-mark that lands after a build captured
    /// its start-seq bumps the row's `seq` above the bound, so the build's bounded clear
    /// skips it and the newer mark survives (a lost update at row granularity is prevented).
    /// Reverting the `seq <= ?` predicate on the clear (an unconditional delete) removes the
    /// re-stamped row and this fails.
    #[test]
    fn a_remark_above_the_build_start_seq_survives_the_bounded_clear() {
        let store = Store::in_memory().unwrap();

        // Mark P (seq 1), then a build captures the current start-seq (1) and reads the set.
        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "P.bsl").unwrap();
        let build_start_seq = store.mark_seq_handle().load(Ordering::SeqCst);
        assert_eq!(build_start_seq, 1);
        let read_set = store.context_dirty_paths_bounded("code", build_start_seq).unwrap();
        assert!(
            read_set.contains(&FileKey::configuration("P.bsl")),
            "P is in the build's read set"
        );

        // A fresher drift re-marks P (seq 2) while the build is processing its read set.
        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "P.bsl").unwrap();
        assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 2);

        // The build clears P bounded by ITS start-seq (1); P's row now sits at seq 2, so the
        // newer mark is not lost.
        store
            .clear_context_dirty_bounded("code", CONFIGURATION_ROOT_ID, "P.bsl", build_start_seq)
            .unwrap();
        assert!(
            store.context_dirty_paths("code").unwrap().contains(&FileKey::configuration("P.bsl")),
            "the re-mark stamped after the build started survives the bounded clear",
        );

        // The next build (start-seq 2) does consume it.
        store.clear_context_dirty_bounded("code", CONFIGURATION_ROOT_ID, "P.bsl", 2).unwrap();
        assert!(
            !store.context_dirty_paths("code").unwrap().contains(&FileKey::configuration("P.bsl")),
            "a build whose start-seq covers the re-mark clears it",
        );
    }

    /// Every write to the baseline moves `baseline_version`, whichever connection makes it and
    /// whatever statement shape it takes: the triggers see the rows, not the API. A replace that
    /// resolves its conflict by deleting still fires the insert trigger.
    #[test]
    fn every_baseline_write_moves_the_baseline_version() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let store = Store::open(&path).unwrap();
        let other = Store::open(&path).unwrap();
        let mut version = store.baseline_version().unwrap();
        let mut moved = |label: &str, write: &dyn Fn()| {
            write();
            let now = store.baseline_version().unwrap();
            assert_ne!(now, version, "{label} did not move the baseline version");
            version = now;
        };
        moved("upsert_file", &|| {
            store.upsert_file("", "A.bsl", b"h1", "code").unwrap();
        });
        moved("an update through another connection", &|| {
            other.conn.execute("UPDATE files SET hash = X'01' WHERE path = 'A.bsl'", []).unwrap();
        });
        moved("INSERT OR REPLACE", &|| {
            store
                .conn
                .execute(
                    "INSERT OR REPLACE INTO files (root_id, path, hash, indexed_at, collection) \
                     VALUES ('', 'A.bsl', X'02', 0, 'code')",
                    [],
                )
                .unwrap();
        });
        moved("remove_file", &|| store.remove_file("", "A.bsl", "code").unwrap());
        let manifest = crate::WorkspaceBaselineManifest {
            snapshot_id: "s".to_owned(),
            snapshot_fingerprint: None,
            files: vec![crate::BaselineManifestFile {
                collection: "code".to_owned(),
                root_id: CONFIGURATION_ROOT_ID.to_owned(),
                path: "A.bsl".to_owned(),
                file_fingerprint: "f".to_owned(),
                document_count: 1,
                file_object_id: "o".to_owned(),
            }],
        };
        moved("save_baseline_manifest", &|| store.save_baseline_manifest(&manifest).unwrap());
        moved("a manifest row delete", &|| {
            other.conn.execute("DELETE FROM baseline_manifest_files", []).unwrap();
        });
        moved("clear_baseline_manifest", &|| store.clear_baseline_manifest().unwrap());
    }

    /// A wipe drops the counter with its tables; the reseed is random, so a refresh prepared
    /// before the wipe does not find its version again.
    #[test]
    fn a_wiped_store_does_not_come_back_to_an_old_baseline_version() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let before = Store::open(&path).unwrap().baseline_version().unwrap();
        {
            let store = Store::open(&path).unwrap();
            store
                .conn
                .execute("UPDATE meta SET value = '0' WHERE key = 'schema_version'", [])
                .unwrap();
        }
        let after = Store::open(&path).unwrap().baseline_version().unwrap();
        assert_ne!(before, after, "the wiped store reused the old baseline version");
    }

    /// The mark-seq counter is monotonic and survives a clear: after a marked-then-cleared
    /// row the next mark still gets a strictly higher seq (an atomic counter, not `MAX+1`
    /// over live rows), and a reopen seeds the counter above any persisted row. Without the
    /// non-resetting counter, a cleared table would recycle low seqs and an old build's
    /// bound could consume a brand-new mark.
    #[test]
    fn mark_seq_is_monotonic_across_clears_and_reopens() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        {
            let store = Store::open(&db).unwrap();
            store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "A.bsl").unwrap(); // seq 1
            store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "B.bsl").unwrap(); // seq 2
            assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 2);
            // Clear A: the live MAX(seq) drops to 1, but the counter must not rewind.
            store.clear_context_dirty("code", CONFIGURATION_ROOT_ID, "A.bsl").unwrap();
            store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "C.bsl").unwrap(); // seq 3, never reused
            assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 3);
        }
        // Reopen: B (seq 2) and C (seq 3) persist; the counter seeds above the max.
        let store = Store::open(&db).unwrap();
        assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 3);
        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "D.bsl").unwrap(); // seq 4
        assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 4);
    }

    /// Two stores over ONE database file — the shape two daemon generations take while they
    /// overlap on a workspace — draw from the same sequence: every stamp is unique and each
    /// store's next allocation lands above whatever the other just wrote. With a per-process
    /// counter both stores seed from the same `MAX(seq)` and re-issue the same numbers, and
    /// a bounded clear then consumes the other writer's mark against a graph predating it.
    #[test]
    fn two_stores_on_one_file_never_duplicate_or_lower_a_mark_seq() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        let first = Store::open(&db).unwrap();
        let second = Store::open(&db).unwrap();

        let mut seqs = Vec::new();
        for round in 0..3 {
            first
                .mark_context_dirty("code", CONFIGURATION_ROOT_ID, &format!("A{round}.bsl"))
                .unwrap();
            seqs.push(first.mark_seq_handle().load(Ordering::SeqCst));
            second
                .mark_context_dirty("code", CONFIGURATION_ROOT_ID, &format!("B{round}.bsl"))
                .unwrap();
            seqs.push(second.mark_seq_handle().load(Ordering::SeqCst));
        }

        assert_eq!(seqs, vec![1, 2, 3, 4, 5, 6], "the two stores share one rising sequence");
        let persisted: Vec<i64> = {
            let mut stmt =
                first.conn.prepare("SELECT seq FROM context_dirty ORDER BY seq").unwrap();
            stmt.query_map([], |row| row.get(0)).unwrap().collect::<Result<_, _>>().unwrap()
        };
        assert_eq!(persisted, vec![1, 2, 3, 4, 5, 6], "no stamp is duplicated on disk");
    }

    /// A store's own high-water only tracks what IT allocated, so a bound taken from it would
    /// sit below another writer's marks forever — and a mark no bound ever covers is a mark no
    /// publish ever consumes. The persisted counter is what a build reads instead, and it sees
    /// every writer's stamps.
    #[test]
    fn the_persisted_mark_seq_sees_marks_this_store_did_not_stamp() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        let mine = Store::open(&db).unwrap();
        let other = Store::open(&db).unwrap();

        mine.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Mine.bsl").unwrap(); // seq 1
        other.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "Theirs.bsl").unwrap(); // seq 2

        assert_eq!(
            mine.mark_seq_handle().load(Ordering::SeqCst),
            1,
            "the local mirror never saw the other writer's stamp",
        );
        assert_eq!(
            Store::persisted_mark_seq(&db).unwrap(),
            2,
            "but the persisted counter covers it, so a build's bound consumes that mark",
        );
    }

    /// A database written before the counter existed (rows carrying seqs, no `mark_seq` row)
    /// must not restart the sequence at 1 and re-issue stamps its surviving rows already
    /// hold — the open seeds the counter from those rows.
    #[test]
    fn opening_a_pre_counter_database_seeds_above_surviving_marks() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db = dir.path().join("search.db");
        {
            let store = Store::open(&db).unwrap();
            store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "A.bsl").unwrap(); // seq 1
            store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "B.bsl").unwrap(); // seq 2
            store.conn.execute("DELETE FROM meta WHERE key = 'mark_seq'", []).unwrap();
        }

        let store = Store::open(&db).unwrap();
        assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 2);
        store.mark_context_dirty("code", CONFIGURATION_ROOT_ID, "C.bsl").unwrap();
        assert_eq!(store.mark_seq_handle().load(Ordering::SeqCst), 3);
    }

    #[test]
    fn context_write_does_not_bump_generation_but_clearing_embedding_does() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"body");
        let vec = vec![1.0f32, 0.0, 0.0];
        store
            .reindex_file_with_context(
                CONFIGURATION_ROOT_ID,
                "F.bsl",
                hash.as_bytes(),
                &[sample_chunk("П")],
                Some(std::slice::from_ref(&vec)),
                Some(&[Some("старый контекст".to_owned())]),
            )
            .unwrap();
        let chunk_id = store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "F.bsl").unwrap()[0];

        let gen0 = store.embedding_generation().unwrap();
        // Rewriting only graph_context must NOT bump the vector generation — the
        // `chunks_gen_upd` trigger fires only `AFTER UPDATE OF embedding`.
        store.set_chunk_graph_context(chunk_id, Some("новый контекст")).unwrap();
        assert_eq!(
            store.embedding_generation().unwrap(),
            gen0,
            "a graph_context-only write leaves the vector generation untouched",
        );
        // Clearing the embedding DOES bump it — the persisted vector sidecar must
        // invalidate when a vector is dropped for re-embed.
        store.clear_chunk_embedding(chunk_id).unwrap();
        assert!(
            store.embedding_generation().unwrap() > gen0,
            "clearing an embedding bumps the vector generation",
        );
    }

    #[test]
    fn remove_file_is_atomic_all_or_nothing() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"body");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "t.bsl",
                hash.as_bytes(),
                &[sample_chunk("П")],
                None,
            )
            .unwrap();
        assert_eq!(store.fts_count().unwrap(), 1);

        // Force the second statement (the `files` delete) to abort, so the whole
        // transaction must roll back. Without the transaction the first statement (the
        // FTS delete) would have committed on its own and left an orphaned state.
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER block_files_delete BEFORE DELETE ON files
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
            )
            .unwrap();

        assert!(
            store.remove_file(CONFIGURATION_ROOT_ID, "t.bsl", "code").is_err(),
            "the aborted delete surfaces an error"
        );
        // The FTS delete rolled back with the aborted files delete — nothing was lost.
        assert_eq!(store.fts_count().unwrap(), 1, "the FTS rows survive a rolled-back removal");
        assert_eq!(store.file_count().unwrap(), 1, "the files row survives too");

        store.conn.execute_batch("DROP TRIGGER block_files_delete;").unwrap();
        // With the block lifted the removal now succeeds and clears both together.
        store.remove_file(CONFIGURATION_ROOT_ID, "t.bsl", "code").unwrap();
        assert_eq!(store.fts_count().unwrap(), 0);
        assert_eq!(store.file_count().unwrap(), 0);
    }

    #[test]
    fn remove_file_is_scoped_to_the_callers_collection() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"body");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "only.bsl",
                hash.as_bytes(),
                &[sample_chunk("П")],
                None,
            )
            .unwrap();
        assert_eq!(store.file_count().unwrap(), 1);

        // A removal scoped to a different collection must not touch this file.
        store.remove_file(CONFIGURATION_ROOT_ID, "only.bsl", "platform").unwrap();
        assert_eq!(store.file_count().unwrap(), 1, "a mismatched collection removes nothing");

        // The correctly-scoped removal clears it.
        store.remove_file(CONFIGURATION_ROOT_ID, "only.bsl", "code").unwrap();
        assert_eq!(store.file_count().unwrap(), 0);
    }

    #[test]
    fn embedding_generation_advances_on_indexed_set_changes() {
        let mut store = Store::in_memory().unwrap();
        // Pin the conservative pragma: the cascade bump must hold even with recursive triggers off.
        store.conn.execute_batch("PRAGMA recursive_triggers = OFF;").unwrap();

        let g0 = store.embedding_generation().unwrap();

        // Insert two chunks -> two INSERT trigger firings.
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "m.bsl",
                b"h0",
                &[sample_chunk("Один"), sample_chunk("Два")],
                None,
            )
            .unwrap();
        let g_after_insert = store.embedding_generation().unwrap();
        assert!(g_after_insert > g0, "insert must advance the generation");

        // In-place embedding update -> UPDATE OF embedding trigger.
        let id: i64 =
            store.conn.query_row("SELECT id FROM chunks LIMIT 1", [], |r| r.get(0)).unwrap();
        store.set_chunk_embedding(id, &[0.1_f32, 0.2, 0.3]).unwrap();
        let g_after_update = store.embedding_generation().unwrap();
        assert!(g_after_update > g_after_insert, "embedding update must advance the generation");

        // A non-embedding column update must NOT advance it (the index is unaffected).
        store
            .conn
            .execute("UPDATE chunks SET line_end = line_end + 1 WHERE id = ?1", params![id])
            .unwrap();
        assert_eq!(
            store.embedding_generation().unwrap(),
            g_after_update,
            "a non-embedding update must not advance the generation"
        );

        // File removal cascades to chunks; `files_gen_del` guarantees an advance regardless of
        // whether the cascade fires the chunk delete trigger.
        store.remove_file(CONFIGURATION_ROOT_ID, "m.bsl", "code").unwrap();
        assert!(
            store.embedding_generation().unwrap() > g_after_update,
            "file removal (cascade delete) must advance the generation"
        );
        assert_eq!(store.chunk_count().unwrap(), 0);
    }

    #[test]
    fn structural_wipe_removes_persisted_vector_artifacts() {
        use crate::index::VectorIndex;

        const DIM: usize = 4;
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");

        // Seed one embedded chunk and persist a vector index + sidecar beside the DB.
        {
            let mut store = Store::open(&db_path).unwrap();
            let emb = vec![0.1_f32, 0.2, 0.3, 0.4];
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "f.bsl",
                    b"h0",
                    &[sample_chunk("П")],
                    Some(&[emb]),
                )
                .unwrap();
            let (generation, data) = store.load_all_embeddings_with_generation(DIM).unwrap();
            let index = VectorIndex::build(DIM, &data).unwrap();
            let key = crate::vector_persist::PersistKey {
                db_path: store.db_path(),
                model_id: "test-model",
                dim: DIM,
            };
            crate::vector_persist::persist(&index, &key, generation).unwrap();

            // Simulate a future structural-schema change: stamp a different version so the next
            // open wipes the derived cache (which drops `meta` and resets the generation counter).
            store
                .conn
                .execute("UPDATE meta SET value = '999' WHERE key = 'schema_version'", [])
                .unwrap();
        }

        let usearch = dir.path().join("search.db.usearch");
        let sidecar = dir.path().join("search.db.usearch.json");
        assert!(usearch.exists() && sidecar.exists(), "artifacts persisted before the wipe");

        // Reopening sees the version mismatch, wipes the tables, and must delete the stale
        // artifacts so the reset generation (0) can never match the old sidecar.
        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.chunk_count().unwrap(), 0, "wipe emptied the chunks");
        assert!(!usearch.exists(), "stale index file removed by the wipe");
        assert!(!sidecar.exists(), "stale sidecar removed by the wipe");
        let key = crate::vector_persist::PersistKey {
            db_path: store.db_path(),
            model_id: "test-model",
            dim: DIM,
        };
        assert!(
            crate::vector_persist::try_load(&store, &key).is_none(),
            "no stale index is served over the emptied database"
        );
    }

    #[test]
    fn structural_wipe_aborts_when_stale_sidecar_cannot_be_removed() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");

        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "f.bsl",
                    b"h0",
                    &[sample_chunk("П")],
                    Some(&[vec![0.1, 0.2, 0.3, 0.4]]),
                )
                .unwrap();
            store
                .conn
                .execute("UPDATE meta SET value = '999' WHERE key = 'schema_version'", [])
                .unwrap();
        }

        // Make the sidecar path un-removable as a plain file by turning it into a (non-empty)
        // directory, so `fs::remove_file` fails with a non-`NotFound` error. The wipe must abort
        // rather than empty the DB while a loadable sidecar survives.
        let sidecar = dir.path().join("search.db.usearch.json");
        std::fs::create_dir_all(sidecar.join("blocker")).unwrap();

        assert!(
            Store::open(&db_path).is_err(),
            "a structural wipe must fail closed when the stale sidecar cannot be removed"
        );

        // Once the obstruction is gone, the wipe proceeds and the DB is reconciled.
        std::fs::remove_dir_all(&sidecar).unwrap();
        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.chunk_count().unwrap(), 0);
    }

    #[test]
    fn missing_generation_row_on_current_schema_invalidates_artifacts() {
        use crate::index::VectorIndex;

        const DIM: usize = 4;
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("search.db");

        {
            let mut store = Store::open(&db_path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "f.bsl",
                    b"h0",
                    &[sample_chunk("П")],
                    Some(&[vec![0.1, 0.2, 0.3, 0.4]]),
                )
                .unwrap();
            let (generation, data) = store.load_all_embeddings_with_generation(DIM).unwrap();
            let index = VectorIndex::build(DIM, &data).unwrap();
            let key = crate::vector_persist::PersistKey {
                db_path: store.db_path(),
                model_id: "test-model",
                dim: DIM,
            };
            crate::vector_persist::persist(&index, &key, generation).unwrap();
            assert!(crate::vector_persist::try_load(&store, &key).is_some());

            // Corruption: the counter row vanishes while the schema version stays current, so no
            // structural wipe runs. The reset counter must not silently come back as 0 and validate
            // the old sidecar (which would serve a possibly-stale index).
            store.conn.execute("DELETE FROM meta WHERE key = 'embedding_generation'", []).unwrap();
        }

        let sidecar = dir.path().join("search.db.usearch.json");
        assert!(sidecar.exists(), "sidecar present before the corrupt reopen");

        let store = Store::open(&db_path).unwrap();
        assert_eq!(store.embedding_generation().unwrap(), 0, "counter reseeded");
        assert!(!sidecar.exists(), "stale sidecar removed when the counter had to be recreated");
        let key = crate::vector_persist::PersistKey {
            db_path: store.db_path(),
            model_id: "test-model",
            dim: DIM,
        };
        assert!(
            crate::vector_persist::try_load(&store, &key).is_none(),
            "no stale index is served after the counter was recreated"
        );
    }

    #[test]
    fn reindex_replaces_chunks() {
        let mut store = Store::in_memory().unwrap();
        let hash1 = blake3::hash(b"v1");
        let hash2 = blake3::hash(b"v2");

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "mod.bsl",
                hash1.as_bytes(),
                &[sample_chunk("Первая"), sample_chunk("Вторая")],
                None,
            )
            .unwrap();
        assert_eq!(store.chunk_count().unwrap(), 2);

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "mod.bsl",
                hash2.as_bytes(),
                &[sample_chunk("Новая")],
                None,
            )
            .unwrap();
        assert_eq!(store.chunk_count().unwrap(), 1);
        assert_eq!(store.file_count().unwrap(), 1);
    }

    #[test]
    fn file_hash_lookup() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"content");

        assert!(store.file_hash(CONFIGURATION_ROOT_ID, "test.bsl").unwrap().is_none());

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("Тест")],
                None,
            )
            .unwrap();

        let stored = store.file_hash(CONFIGURATION_ROOT_ID, "test.bsl").unwrap().unwrap();
        assert_eq!(stored, hash.as_bytes());
    }

    #[test]
    fn embeddings_roundtrip() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        let embedding = vec![0.1f32, 0.2, 0.3, 0.4];

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("Тест")],
                Some(std::slice::from_ref(&embedding)),
            )
            .unwrap();

        let loaded = store.load_all_embeddings(4).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].1, embedding);
    }

    #[test]
    fn embedding_profile_claim_blocks_unproven_and_foreign_vectors() {
        let hash = blake3::hash(b"profile-test");
        let document = [sample_chunk("Профиль")];
        let vector = [vec![0.1_f32, 0.2]];
        let mut unproven = Store::in_memory().unwrap();
        unproven
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "profile.bsl",
                hash.as_bytes(),
                &document,
                Some(&vector),
            )
            .unwrap();
        let before = unproven.load_all_embeddings(2).unwrap();
        assert!(unproven
            .reindex_file_with_identity(
                CONFIGURATION_ROOT_ID,
                "profile.bsl",
                hash.as_bytes(),
                &document,
                Some(&vector),
                None,
                "profile-v1:new-inputs",
                2,
            )
            .is_err());
        assert_eq!(unproven.load_all_embeddings(2).unwrap(), before);
        assert!(!unproven.text_search("Профиль", 1, Some("code")).unwrap().is_empty());
        assert_eq!(
            unproven
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM meta WHERE key = ?1",
                    [PROFILE_IDENTITY_KEY],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );

        let mut claimed = Store::in_memory().unwrap();
        claimed
            .reindex_file_with_identity(
                CONFIGURATION_ROOT_ID,
                "profile.bsl",
                hash.as_bytes(),
                &document,
                Some(&vector),
                None,
                "profile-v1:active",
                2,
            )
            .unwrap();
        assert_eq!(
            claimed.load_all_embeddings_with_profile("profile-v1:active", 2).unwrap().1.len(),
            1
        );
        let chunk_id =
            claimed.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "profile.bsl").unwrap()[0];
        assert!(claimed.set_chunk_embedding(chunk_id, &[9.0, 9.0]).is_err());
        assert!(claimed
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "profile.bsl",
                hash.as_bytes(),
                &[sample_chunk("Legacy write")],
                Some(&[vec![9.0, 9.0]]),
            )
            .is_err());
        assert_eq!(
            claimed.load_all_embeddings_with_profile("profile-v1:active", 2).unwrap().1[0].1,
            vector[0]
        );
        assert!(claimed.load_all_embeddings_with_profile("wire-alias", 2).is_err());
        assert!(claimed.load_all_embeddings_with_profile("profile-v1:other", 2).is_err());
    }

    #[test]
    fn raw_embedding_profile_claims_fresh_vectors_but_not_legacy_vectors() {
        let raw_model = "fixture-model";
        let hash = blake3::hash(b"raw-profile-test");
        let documents = [sample_chunk("Known vector")];
        let vectors = [vec![0.25_f32, 0.75]];

        let mut fresh = Store::in_memory().unwrap();
        fresh
            .reindex_file_with_identity(
                CONFIGURATION_ROOT_ID,
                "fresh.bsl",
                hash.as_bytes(),
                &documents,
                Some(&vectors),
                None,
                raw_model,
                2,
            )
            .unwrap();
        assert!(fresh.embedding_profile_matches(raw_model, 2).unwrap());
        let fresh_documents = fresh.load_indexed_documents(Some("code")).unwrap();
        let fresh_vectors = fresh
            .reusable_embeddings_for_documents(
                CONFIGURATION_ROOT_ID,
                "fresh.bsl",
                "code",
                &fresh_documents,
                raw_model,
                2,
                None,
            )
            .unwrap();
        assert_eq!(fresh_vectors.len(), 1);
        assert_eq!(fresh_vectors[0].as_ref().unwrap().vector, vectors[0]);

        let mut legacy = Store::in_memory().unwrap();
        legacy
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "legacy.bsl",
                hash.as_bytes(),
                &documents,
                Some(&vectors),
            )
            .unwrap();
        assert_eq!(
            legacy
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM meta WHERE key IN (?1, ?2)",
                    params![PROFILE_IDENTITY_KEY, PROFILE_DIMENSION_KEY],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0,
            "identity-blind legacy writes must not claim their vectors"
        );
        assert!(
            legacy
                .reusable_embeddings_for_documents(
                    CONFIGURATION_ROOT_ID,
                    "legacy.bsl",
                    "code",
                    &legacy.load_indexed_documents(Some("code")).unwrap(),
                    raw_model,
                    2,
                    None,
                )
                .unwrap()
                .iter()
                .all(Option::is_none),
            "legacy vectors without proven identity must not be reused"
        );
    }

    #[test]
    fn legacy_profile_probe_stops_after_finding_one_vector() {
        let mut store = Store::in_memory().unwrap();
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "large.bsl",
                b"large",
                &[sample_chunk("seed")],
                Some(&[vec![0.5_f32, 0.25]]),
            )
            .unwrap();
        let file_id = store
            .conn
            .query_row(
                "SELECT id FROM files WHERE root_id = ?1 AND path = ?2 AND collection = 'code'",
                params![CONFIGURATION_ROOT_ID, "large.bsl"],
                |row| row.get::<_, i64>(0),
            )
            .unwrap();
        store.conn.execute_batch("DROP TRIGGER chunks_gen_ins;").unwrap();
        store
            .conn
            .execute(
                "WITH digits(x) AS (VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9)),
                 numbers(n) AS (
                    SELECT a.x + 10*b.x + 100*c.x + 1000*d.x + 10000*e.x
                    FROM digits a, digits b, digits c, digits d, digits e
                 )
                 INSERT INTO chunks(file_id, kind, symbol_name, is_export, line_start, line_end, text, embedding)
                 SELECT ?1, 'procedure', printf('bulk-%d', n), 0, 1, 1, 'x', x'000000000000803f'
                 FROM numbers",
                [file_id],
            )
            .unwrap();

        let mut statement = store.conn.prepare(HAS_STORED_EMBEDDINGS_SQL).unwrap();
        assert!(statement.query_row([], |row| row.get::<_, bool>(0)).unwrap());
        let vm_steps = statement.get_status(rusqlite::StatementStatus::VmStep);
        assert!(vm_steps < 100, "EXISTS must stop at its first row; VM steps={vm_steps}");
        assert!(store.embedding_profile_matches("unknown-model", 2).unwrap());
        assert_eq!(
            store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM meta WHERE key IN (?1, ?2)",
                    params![PROFILE_IDENTITY_KEY, PROFILE_DIMENSION_KEY],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0,
            "the fast legacy probe must keep unknown vectors unclaimed"
        );
    }

    #[test]
    fn reuse_plan_reads_vector_blobs_only_for_exact_payload_hits() {
        let mut store = Store::in_memory().unwrap();
        let chunk = sample_chunk("Method");
        let vector = vec![0.25_f32, 0.75, 0.5];
        store
            .reindex_file_with_identity(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                b"old",
                std::slice::from_ref(&chunk),
                Some(std::slice::from_ref(&vector)),
                None,
                "reuse-blob-probe",
                3,
            )
            .unwrap();
        let document = store.load_indexed_documents(Some("code")).unwrap().remove(0);
        let plan = store
            .plan_reusable_embeddings_for_documents(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                "code",
                std::slice::from_ref(&document),
                "reuse-blob-probe",
                3,
                None,
            )
            .unwrap();
        let hit = store
            .hydrate_reusable_embedding_plan(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                "code",
                &plan,
                "reuse-blob-probe",
                3,
                None,
            )
            .unwrap();
        assert_eq!(hit.blob_reads, 1);
        assert_eq!(hit.candidates[0].as_ref().unwrap().vector, vector);

        let mut changed = document.clone();
        changed.text.push_str(" changed");
        let miss_plan = store
            .plan_reusable_embeddings_for_documents(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                "code",
                std::slice::from_ref(&changed),
                "reuse-blob-probe",
                3,
                None,
            )
            .unwrap();
        let miss = store
            .hydrate_reusable_embedding_plan(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                "code",
                &miss_plan,
                "reuse-blob-probe",
                3,
                None,
            )
            .unwrap();
        assert_eq!(miss.blob_reads, 0);
        assert_eq!(miss_plan.payload_misses, 1);
        assert!(miss.candidates[0].is_none());

        let pending = [sample_chunk("Pending")];
        store
            .reindex_file_with_identity(
                CONFIGURATION_ROOT_ID,
                "Pending.bsl",
                b"pending",
                &pending,
                None,
                None,
                "reuse-blob-probe",
                3,
            )
            .unwrap();
        let pending_doc = store
            .load_indexed_documents(Some("code"))
            .unwrap()
            .into_iter()
            .find(|document| document.path == "Pending.bsl")
            .unwrap();
        let pending_plan = store
            .plan_reusable_embeddings_for_documents(
                CONFIGURATION_ROOT_ID,
                "Pending.bsl",
                "code",
                std::slice::from_ref(&pending_doc),
                "reuse-blob-probe",
                3,
                None,
            )
            .unwrap();
        assert_eq!(pending_plan.pending_misses, 1);
    }

    #[test]
    fn reuse_lookup_and_replacement_reject_changed_payload_components() {
        use crate::IndexedDocument;

        let model = "reuse-model";
        let old_path = "Module.bsl";
        let old_chunk = sample_chunk("Method");
        let old_context = Some("Calls: Old\n".to_owned());

        fn indexed(path: &str, chunk: &Chunk, context: Option<String>) -> IndexedDocument {
            IndexedDocument {
                collection: "code".to_owned(),
                root_id: CONFIGURATION_ROOT_ID.to_owned(),
                path: path.to_owned(),
                symbol_name: chunk.name.clone(),
                kind: match chunk.kind {
                    ChunkKind::ModuleHeader => "header",
                    ChunkKind::Procedure => "procedure",
                    ChunkKind::Function => "function",
                }
                .to_owned(),
                line_start: chunk.line_start,
                line_end: chunk.line_end,
                text: chunk.text.clone(),
                content_hash: "fixture".to_owned(),
                graph_context: context,
                source_span: None,
            }
        }

        #[derive(Clone, Copy, Debug)]
        enum Change {
            Path,
            Kind,
            Symbol,
            Context,
            Text,
        }
        for change in [Change::Path, Change::Kind, Change::Symbol, Change::Context, Change::Text] {
            let mut store = Store::in_memory().unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    old_path,
                    b"old",
                    std::slice::from_ref(&old_chunk),
                    Some(&[vec![0.25_f32, 0.75, 0.5]]),
                    Some(std::slice::from_ref(&old_context)),
                    model,
                    3,
                )
                .unwrap();
            let old_doc = indexed(old_path, &old_chunk, old_context.clone());
            let candidate = store
                .reusable_embeddings_for_documents(
                    CONFIGURATION_ROOT_ID,
                    old_path,
                    "code",
                    std::slice::from_ref(&old_doc),
                    model,
                    3,
                    None,
                )
                .unwrap()
                .into_iter()
                .next()
                .unwrap()
                .expect("the exact old payload is reusable");
            let mut target_path = old_path;
            let mut target_chunk = old_chunk.clone();
            let mut target_context = old_context.clone();
            match change {
                Change::Path => target_path = "Moved/Other.bsl",
                Change::Kind => target_chunk.kind = ChunkKind::Function,
                Change::Symbol => target_chunk = sample_chunk("OtherMethod"),
                Change::Context => target_context = Some("Calls: New\n".to_owned()),
                Change::Text => target_chunk.text = target_chunk.text.replace("Method", "Changed"),
            }
            let target_doc = indexed(target_path, &target_chunk, target_context.clone());
            assert_ne!(
                candidate.semantic_key,
                crate::document::semantic_key_for_indexed_document(&target_doc),
                "each negative-control fixture must change the effective payload key"
            );
            assert!(store
                .reusable_embeddings_for_documents(
                    CONFIGURATION_ROOT_ID,
                    old_path,
                    "code",
                    std::slice::from_ref(&target_doc),
                    model,
                    3,
                    None,
                )
                .unwrap()[0]
                .is_none());

            // Supply the exact old candidate deliberately: the replacement transaction must
            // compare it against the new path/kind/symbol/context/text before installing it.
            let candidate_plan = [Some(candidate)];
            store
                .reindex_file_with_identity_reuse_and_source_spans(
                    CONFIGURATION_ROOT_ID,
                    target_path,
                    b"new",
                    std::slice::from_ref(&target_chunk),
                    None,
                    Some(std::slice::from_ref(&target_context)),
                    model,
                    3,
                    None,
                    &[],
                    Some(&candidate_plan),
                )
                .unwrap();
            let target_id =
                store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, target_path).unwrap()[0];
            assert!(store
                .load_pending_embedding_documents("code")
                .unwrap()
                .iter()
                .any(|(id, document)| *id == target_id && document.path == target_path));
            assert!(
                !store.load_all_embeddings(3).unwrap().iter().any(|(id, _)| *id == target_id),
                "changed payload component {change:?} received the old vector"
            );
        }
    }

    #[test]
    fn reuse_lookup_rejects_model_dimension_text_version_and_token_claim_drift() {
        use crate::IndexedDocument;

        let model = "reuse-profile";
        let chunk = sample_chunk("Method");
        let document = IndexedDocument {
            collection: "code".to_owned(),
            root_id: CONFIGURATION_ROOT_ID.to_owned(),
            path: "Module.bsl".to_owned(),
            symbol_name: chunk.name.clone(),
            kind: "procedure".to_owned(),
            line_start: chunk.line_start,
            line_end: chunk.line_end,
            text: chunk.text.clone(),
            content_hash: "fixture".to_owned(),
            graph_context: None,
            source_span: None,
        };
        for drift in ["model", "dimension", "text_version", "token_claim"] {
            let mut store = Store::in_memory().unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"old",
                    std::slice::from_ref(&chunk),
                    Some(&[vec![0.5_f32, 0.25, 0.75]]),
                    None,
                    model,
                    3,
                )
                .unwrap();
            let candidate = store
                .reusable_embeddings_for_documents(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    "code",
                    std::slice::from_ref(&document),
                    model,
                    3,
                    None,
                )
                .unwrap()[0]
                .clone()
                .expect("exact profile should be reusable");
            let (lookup_model, lookup_dim, lookup_claim) = match drift {
                "model" => ("another-model", 3, None),
                "dimension" => (model, 4, None),
                "token_claim" => (model, 3, Some("profile-v1:other-tokenizer")),
                _ => (model, 3, None),
            };
            if drift == "text_version" {
                store.conn.pragma_update(None, "user_version", EMBED_TEXT_VERSION - 1).unwrap();
            }
            assert!(
                store
                    .reusable_embeddings_for_documents(
                        CONFIGURATION_ROOT_ID,
                        "Module.bsl",
                        "code",
                        std::slice::from_ref(&document),
                        lookup_model,
                        lookup_dim,
                        lookup_claim,
                    )
                    .unwrap()[0]
                    .is_none(),
                "{drift} mismatch must be a reuse miss"
            );

            let candidate_plan = [Some(candidate)];
            let result = store.reindex_file_with_identity_reuse_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                b"new",
                std::slice::from_ref(&chunk),
                None,
                None,
                lookup_model,
                lookup_dim,
                lookup_claim,
                &[],
                Some(&candidate_plan),
            );
            if drift == "text_version" {
                result.unwrap();
                assert!(store.load_pending_embedding_documents("code").unwrap().len() == 1);
                assert!(store.load_all_embeddings(3).unwrap().is_empty());
            } else {
                assert!(result.is_err(), "{drift} mismatch must fail closed");
                assert_eq!(store.load_all_embeddings(3).unwrap().len(), 1);
                assert!(store.load_pending_embedding_documents("code").unwrap().is_empty());
            }
        }
    }

    #[test]
    fn reuse_transfer_preserves_source_spans_and_rolls_back_atomically() {
        let mut store = Store::in_memory().unwrap();
        let model = "reuse-spans";
        let old_chunk = sample_chunk("Method");
        let vector = vec![0.25_f32, 0.75, 0.5];
        store
            .reindex_file_with_identity_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                b"old",
                std::slice::from_ref(&old_chunk),
                Some(std::slice::from_ref(&vector)),
                None,
                model,
                3,
                None,
                &[Some(source_span())],
            )
            .unwrap();
        let old_doc = store.load_indexed_documents(Some("code")).unwrap().remove(0);
        let candidate = store
            .reusable_embeddings_for_documents(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                "code",
                std::slice::from_ref(&old_doc),
                model,
                3,
                None,
            )
            .unwrap();
        assert!(candidate[0].is_some());
        let new_span = SourceSpan { parent_symbol: "NewParent".to_owned(), ..source_span() };
        store
            .reindex_file_with_identity_reuse_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                b"new",
                std::slice::from_ref(&old_chunk),
                None,
                None,
                model,
                3,
                None,
                &[Some(new_span.clone())],
                Some(&candidate),
            )
            .unwrap();
        let documents = store.load_indexed_documents(Some("code")).unwrap();
        assert_eq!(documents[0].source_span, Some(new_span.clone()));
        assert_eq!(store.load_all_embeddings(3).unwrap()[0].1, vector);
        assert!(store.load_pending_embedding_documents("code").unwrap().is_empty());

        let before_hash = store.file_hash(CONFIGURATION_ROOT_ID, "Module.bsl").unwrap();
        let before_ids =
            store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "Module.bsl").unwrap();
        let before_vectors = store.load_all_embeddings(3).unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER reject_reused_source_span BEFORE INSERT ON chunk_source_spans
                 BEGIN SELECT RAISE(FAIL, 'rollback after planned vector transfer'); END;",
            )
            .unwrap();
        assert!(store
            .reindex_file_with_identity_reuse_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "Module.bsl",
                b"rollback",
                std::slice::from_ref(&old_chunk),
                None,
                None,
                model,
                3,
                None,
                &[Some(source_span())],
                Some(&candidate),
            )
            .is_err());
        assert_eq!(store.file_hash(CONFIGURATION_ROOT_ID, "Module.bsl").unwrap(), before_hash);
        assert_eq!(
            store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "Module.bsl").unwrap(),
            before_ids
        );
        assert_eq!(store.load_all_embeddings(3).unwrap(), before_vectors);
        assert_eq!(
            store.load_indexed_documents(Some("code")).unwrap()[0].source_span,
            Some(new_span)
        );
    }

    #[test]
    fn late_payload_write_does_not_resurrect_deleted_or_reset_rows() {
        let chunk = sample_chunk("Method");
        for reset_root in [false, true] {
            let mut store = Store::in_memory().unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"before",
                    std::slice::from_ref(&chunk),
                    Some(&[vec![0.25_f32, 0.75, 0.5]]),
                    None,
                    "late-write-profile",
                    3,
                )
                .unwrap();
            let row_id =
                store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "Module.bsl").unwrap()[0];
            store.clear_chunk_embedding(row_id).unwrap();
            let document = store.load_indexed_documents(Some("code")).unwrap().remove(0);
            let old_key = crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                document.graph_context.as_deref().unwrap_or(""),
                &document.text,
            );

            if reset_root {
                let changed_root_ids = HashSet::from([CONFIGURATION_ROOT_ID.to_owned()]);
                let transition = store
                    .apply_workspace_roots_transition(
                        WorkspaceStoreTransition {
                            changed_root_ids: &changed_root_ids,
                            cleanup: &HashSet::new(),
                            upserts: &[],
                            token_layout_claim: None,
                        },
                        &mut || ControlFlow::Continue(()),
                    )
                    .unwrap();
                assert!(transition.is_continue());
            } else {
                store.remove_file(CONFIGURATION_ROOT_ID, "Module.bsl", "code").unwrap();
            }

            let late = store.set_chunk_payload_embeddings_with_token_layout(
                &[(row_id, old_key, vec![0.25, 0.75, 0.5])],
                ("late-write-profile", 3),
                None,
            );
            assert!(late.is_err(), "a late HTTP result must fail after delete/reset");
            assert!(store
                .chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "Module.bsl")
                .unwrap()
                .is_empty());
            assert!(store.load_all_embeddings(3).unwrap().is_empty());
            assert!(store.load_pending_embedding_documents("code").unwrap().is_empty());
        }
    }

    #[test]
    fn late_payload_write_rejects_profile_and_text_version_drift() {
        let chunk = sample_chunk("Method");
        for drift in ["profile", "text_version"] {
            let mut store = Store::in_memory().unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"before",
                    std::slice::from_ref(&chunk),
                    Some(&[vec![0.25_f32, 0.75, 0.5]]),
                    None,
                    "late-write-profile",
                    3,
                )
                .unwrap();
            let row_id =
                store.chunk_ids_for_file("code", CONFIGURATION_ROOT_ID, "Module.bsl").unwrap()[0];
            store.clear_chunk_embedding(row_id).unwrap();
            let document = store.load_indexed_documents(Some("code")).unwrap().remove(0);
            let key = crate::document::semantic_key_from_parts(
                &document.path,
                &document.kind,
                &document.symbol_name,
                document.graph_context.as_deref().unwrap_or(""),
                &document.text,
            );
            if drift == "profile" {
                store
                    .conn
                    .execute(
                        "UPDATE meta SET value = 'late-write-other-profile' WHERE key = ?1",
                        [PROFILE_IDENTITY_KEY],
                    )
                    .unwrap();
            } else {
                store.conn.pragma_update(None, "user_version", EMBED_TEXT_VERSION - 1).unwrap();
            }

            let result = store.set_chunk_payload_embeddings_with_token_layout(
                &[(row_id, key, vec![0.25, 0.75, 0.5])],
                ("late-write-profile", 3),
                None,
            );
            assert!(result.is_err(), "late write must reject {drift} drift");
            assert!(store.load_all_embeddings(3).unwrap().is_empty());
            assert_eq!(store.load_pending_embedding_documents("code").unwrap().len(), 1);
        }
    }

    fn source_span() -> SourceSpan {
        SourceSpan {
            parent_symbol: "A".to_owned(),
            byte_start: 0,
            byte_end: 3,
            parent_byte_start: 0,
            parent_byte_end: 3,
            part_index: 1,
            part_count: 1,
        }
    }

    #[test]
    fn token_layout_accepts_real_module_header_ingest_and_reopen() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("header-layout.db");
        let claim = "profile-v1:header-layout-test";
        let source = "Перем А;\r\n  \r\n";
        let source_chunks = code_chunk::Chunker::source_chunks(source);
        assert_eq!(source_chunks.len(), 1);
        let prepared = &source_chunks[0];
        assert_eq!(prepared.chunk.kind, ChunkKind::ModuleHeader);
        assert!(prepared.chunk.name.is_empty());
        let chunks = vec![prepared.chunk.clone()];
        let spans = vec![Some(SourceSpan {
            parent_symbol: prepared.chunk.name.clone(),
            byte_start: prepared.source_byte_start,
            byte_end: prepared.source_byte_end,
            parent_byte_start: prepared.source_byte_start,
            parent_byte_end: prepared.source_byte_end,
            part_index: 1,
            part_count: 1,
        })];

        {
            let mut store = Store::open(&path).unwrap();
            store
                .reindex_file_with_identity_and_source_spans(
                    CONFIGURATION_ROOT_ID,
                    "header.bsl",
                    blake3::hash(source.as_bytes()).as_bytes(),
                    &chunks,
                    None,
                    None,
                    claim,
                    2,
                    Some(claim),
                    &spans,
                )
                .unwrap();
            store.ensure_token_layout_claim("token-segments-v1", claim).unwrap();
        }

        let reopened = Store::open(&path).unwrap();
        reopened.ensure_token_layout_claim("token-segments-v1", claim).unwrap();
        let documents = reopened
            .load_indexed_documents_with_token_layout_claim(Some("code"), Some(claim))
            .unwrap();
        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].source_span, spans[0]);
    }

    /// Damaged provenance must not take the preserved text with it: lexical readers serve the
    /// chunk without a span whether the damage is a negative, an oversized or a non-numeric value.
    #[test]
    fn damaged_source_span_values_leave_lexical_readers_serving_the_chunk() {
        let claim = "profile-v1:token-layout-test";
        for damage in ["part_index = -1", "byte_end = 4294967296", "part_count = 'x'"] {
            let mut store = Store::in_memory().unwrap();
            for (path, overlay) in [("a.bsl", false), ("overlay.bsl", true)] {
                if overlay {
                    store
                        .upsert_overlay_file_with_chunks_and_source_spans(
                            CONFIGURATION_ROOT_ID,
                            path,
                            b"overlay",
                            "code",
                            &[sample_chunk("Overlay")],
                            None,
                            None,
                            Some(claim),
                            &[Some(source_span())],
                        )
                        .unwrap();
                } else {
                    store
                        .reindex_file_with_identity_and_source_spans(
                            CONFIGURATION_ROOT_ID,
                            path,
                            b"hash",
                            &[sample_chunk("A")],
                            None,
                            None,
                            claim,
                            2,
                            Some(claim),
                            &[Some(source_span())],
                        )
                        .unwrap();
                }
            }
            for table in ["chunk_source_spans", "overlay_chunk_source_spans"] {
                store.conn.execute(&format!("UPDATE {table} SET {damage}"), []).unwrap();
            }

            let hit = store.text_search("A", 10, Some("code")).unwrap();
            let chunk_id = hit[0].chunk_id;
            assert_eq!(store.chunk_by_id(chunk_id).unwrap().unwrap().source_span, None, "{damage}");
            assert_eq!(
                store.chunks_by_ids(&[chunk_id]).unwrap()[&chunk_id].source_span,
                None,
                "{damage}"
            );
            let documents = store.load_indexed_documents(Some("code")).unwrap();
            assert_eq!(documents.len(), 1, "{damage}");
            assert!(documents.iter().all(|document| document.source_span.is_none()), "{damage}");
            let overlay_ids = store
                .conn
                .prepare("SELECT id FROM overlay_chunks")
                .unwrap()
                .query_map([], |row| row.get::<_, i64>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(store.overlay_chunks_by_ids(&overlay_ids).unwrap()[0].source_span, None);
        }
    }

    #[test]
    fn token_layout_claim_persists_provenance_and_requires_matching_snapshot_claim() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("token-layout.db");
        let claim = "profile-v1:token-layout-test";
        let vector = [vec![0.25_f32, 0.5]];
        {
            let mut store = Store::open(&path).unwrap();
            store
                .reindex_file_with_identity_and_source_spans(
                    CONFIGURATION_ROOT_ID,
                    "a.bsl",
                    b"hash",
                    &[sample_chunk("A")],
                    Some(&vector),
                    None,
                    claim,
                    2,
                    Some(claim),
                    &[Some(source_span())],
                )
                .unwrap();
            assert_eq!(
                store
                    .conn
                    .query_row("SELECT COUNT(*) FROM chunk_source_spans", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            store
                .upsert_overlay_file_with_chunks_and_source_spans(
                    CONFIGURATION_ROOT_ID,
                    "overlay.bsl",
                    b"overlay",
                    "code",
                    &[sample_chunk("Overlay")],
                    None,
                    None,
                    Some(claim),
                    &[Some(source_span())],
                )
                .unwrap();
            assert_eq!(
                store
                    .conn
                    .query_row("SELECT COUNT(*) FROM overlay_chunk_source_spans", [], |row| row
                        .get::<_, i64>(0))
                    .unwrap(),
                1
            );
            assert!(store
                .load_index_embedding_snapshot_for_profile_with_token_layout(claim, 2, Some(claim),)
                .is_ok());
            assert!(store
                .load_index_embedding_snapshot_for_profile_with_token_layout(claim, 2, None)
                .is_err());
        }

        let store = Store::open(&path).unwrap();
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM overlay_chunk_source_spans", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .load_index_embedding_snapshot_for_profile_with_token_layout(claim, 2, Some(claim))
                .unwrap()
                .1
                .len(),
            1
        );
        let documents = store
            .load_indexed_documents_with_token_layout_claim(Some("code"), Some(claim))
            .unwrap();
        assert_eq!(documents[0].source_span, Some(source_span()));
        let lexical_fallback = store.load_indexed_documents(Some("code")).unwrap();
        assert_eq!(lexical_fallback[0].source_span, Some(source_span()));
        store
            .remove_overlay_file_with_token_layout(
                CONFIGURATION_ROOT_ID,
                "overlay.bsl",
                Some(claim),
            )
            .unwrap();
        assert_eq!(
            store
                .conn
                .query_row("SELECT COUNT(*) FROM overlay_chunk_source_spans", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            0,
            "deleting an overlay chunk cascades to its companion provenance row"
        );
        store.conn.execute("UPDATE chunk_source_spans SET part_index = 0", []).unwrap();
        assert!(store
            .load_index_embedding_snapshot_for_profile_with_token_layout(claim, 2, Some(claim))
            .is_err());
    }

    #[test]
    fn token_layout_refuses_legacy_rows_and_rolls_back_claim_with_failed_metadata_insert() {
        let claim = "profile-v1:token-layout-test";
        let mut legacy = Store::in_memory().unwrap();
        legacy
            .reindex_file(CONFIGURATION_ROOT_ID, "legacy.bsl", b"old", &[sample_chunk("Old")], None)
            .unwrap();
        let old_chunks = legacy.chunk_count().unwrap();
        assert!(legacy
            .reindex_file_with_identity_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "legacy.bsl",
                b"new",
                &[sample_chunk("New")],
                None,
                None,
                claim,
                2,
                Some(claim),
                &[Some(source_span())],
            )
            .is_err());
        assert_eq!(legacy.chunk_count().unwrap(), old_chunks);
        assert!(legacy.file_hash(CONFIGURATION_ROOT_ID, "legacy.bsl").unwrap().is_some());

        let mut rollback = Store::in_memory().unwrap();
        rollback
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_source_span BEFORE INSERT ON chunk_source_spans
                 BEGIN SELECT RAISE(FAIL, 'rejected'); END;",
            )
            .unwrap();
        assert!(rollback
            .reindex_file_with_identity_and_source_spans(
                CONFIGURATION_ROOT_ID,
                "new.bsl",
                b"new",
                &[sample_chunk("New")],
                None,
                None,
                claim,
                2,
                Some(claim),
                &[Some(source_span())],
            )
            .is_err());
        assert_eq!(rollback.file_count().unwrap(), 0);
        assert_eq!(rollback.chunk_count().unwrap(), 0);
        assert_eq!(
            rollback
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM meta WHERE key IN (?1, ?2, ?3)",
                    params![PROFILE_IDENTITY_KEY, PROFILE_DIMENSION_KEY, TOKEN_LAYOUT_CLAIM_KEY],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            0
        );
    }

    #[test]
    fn chunk_by_id_returns_metadata() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "path/to/module.bsl",
                hash.as_bytes(),
                &[sample_chunk("Метод")],
                None,
            )
            .unwrap();

        assert_eq!(store.chunk_count().unwrap(), 1);

        let chunk_id: i64 =
            store.conn.query_row("SELECT id FROM chunks LIMIT 1", [], |r| r.get(0)).unwrap();

        let info = store.chunk_by_id(chunk_id).unwrap().unwrap();
        assert_eq!(info.file_path, "path/to/module.bsl");
        assert_eq!(info.symbol_name, "Метод");
        assert_eq!(info.kind, "procedure");
        assert!(info.is_export);
        assert_eq!(info.annotations.as_deref(), Some("НаСервере"));
    }

    #[test]
    fn chunks_by_ids_matches_individual_lookups() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "path/to/module.bsl",
                hash.as_bytes(),
                &[sample_chunk("Альфа"), sample_chunk("Бета"), sample_chunk("Гамма")],
                None,
            )
            .unwrap();

        let all_ids: Vec<i64> = {
            let mut stmt = store.conn.prepare("SELECT id FROM chunks ORDER BY id").unwrap();
            let rows = stmt.query_map([], |r| r.get::<_, i64>(0)).unwrap();
            rows.map(Result::unwrap).collect()
        };
        assert_eq!(all_ids.len(), 3);

        // Empty ids → empty map, no query.
        assert!(store.chunks_by_ids(&[]).unwrap().is_empty());

        // A subset, requested out of order, must equal the per-id lookups.
        let subset = vec![all_ids[2], all_ids[0]];
        let batch = store.chunks_by_ids(&subset).unwrap();
        assert_eq!(batch.len(), 2);
        for id in &subset {
            let one = store.chunk_by_id(*id).unwrap().unwrap();
            let many = batch.get(id).unwrap();
            assert_eq!(many.file_path, one.file_path);
            assert_eq!(many.symbol_name, one.symbol_name);
            assert_eq!(many.kind, one.kind);
            assert_eq!(many.collection, one.collection);
            assert_eq!(many.line_start, one.line_start);
            assert_eq!(many.line_end, one.line_end);
            assert_eq!(many.text, one.text);
            assert_eq!(many.annotations, one.annotations);
            assert_eq!(many.is_export, one.is_export);
        }
        // The id not requested is absent.
        assert!(!batch.contains_key(&all_ids[1]));

        // A missing id is simply absent from the map (no error).
        let mut missing = all_ids.clone();
        missing.push(999_999);
        let full = store.chunks_by_ids(&missing).unwrap();
        assert_eq!(full.len(), 3);
        assert!(!full.contains_key(&999_999));
    }

    #[test]
    fn remove_file_cascades() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("А"), sample_chunk("Б")],
                None,
            )
            .unwrap();
        assert_eq!(store.chunk_count().unwrap(), 2);

        store.remove_file(CONFIGURATION_ROOT_ID, "test.bsl", "code").unwrap();
        assert_eq!(store.file_count().unwrap(), 0);
        assert_eq!(store.chunk_count().unwrap(), 0);
    }

    #[test]
    fn fts_search_by_symbol_name() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("ОбработкаПроведения"), sample_chunk("ПриСозданииНаСервере")],
                None,
            )
            .unwrap();

        let results = store.text_search("ОбработкаПроведения", 10, None).unwrap();
        assert_eq!(results.len(), 1);

        let info = store.chunk_by_id(results[0].chunk_id).unwrap().unwrap();
        assert_eq!(info.symbol_name, "ОбработкаПроведения");
    }

    #[test]
    fn fts_search_by_text_content() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");

        let mut chunk = sample_chunk("Тест");
        chunk.text =
            "Процедура Тест()\n    СообщитьПользователю(\"Привет\");\nКонецПроцедуры".to_owned();

        store
            .reindex_file(CONFIGURATION_ROOT_ID, "test.bsl", hash.as_bytes(), &[chunk], None)
            .unwrap();

        let results = store.text_search("СообщитьПользователю", 10, None).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn fts_multi_term_query_matches_any_term() {
        let mut store = Store::in_memory().unwrap();

        // One chunk carries only the identifier; the other carries the identifier and the extra
        // words. A multi-word query used to be wrapped as one phrase, matching neither; with the
        // OR fix both surface.
        let mut only_id = sample_chunk("Прочее");
        only_id.text = "Процедура Прочее()\n    ВызватьHTTПМетод();\nКонецПроцедуры".to_owned();
        let mut full = sample_chunk("Отправщик");
        full.text =
            "Процедура Отправщик()\n    ВызватьHTTПМетод(); // отправка запроса\nКонецПроцедуры"
                .to_owned();

        store.reindex_file(CONFIGURATION_ROOT_ID, "a.bsl", b"h0", &[only_id], None).unwrap();
        store.reindex_file(CONFIGURATION_ROOT_ID, "b.bsl", b"h1", &[full], None).unwrap();

        let results = store.text_search("ВызватьHTTПМетод отправка запроса", 10, None).unwrap();
        assert_eq!(results.len(), 2, "OR semantics must surface a chunk matching any term");
    }

    #[test]
    fn fts_dotted_call_term_matches_indexed_code() {
        let mut store = Store::in_memory().unwrap();
        let mut chunk = sample_chunk("Отправщик");
        chunk.text =
            "Процедура Отправщик()\n    КоннекторHTTP.ВызватьМетод();\nКонецПроцедуры".to_owned();
        store.reindex_file(CONFIGURATION_ROOT_ID, "a.bsl", b"h0", &[chunk], None).unwrap();

        // The dotted call is one quoted token; unicode61 makes it an adjacency phrase that still
        // matches the same dotted call in the body.
        let results = store.text_search("КоннекторHTTP.ВызватьМетод()", 10, None).unwrap();
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn fts_punctuation_only_query_is_empty_not_error() {
        let mut store = Store::in_memory().unwrap();
        store
            .reindex_file(CONFIGURATION_ROOT_ID, "a.bsl", b"h0", &[sample_chunk("Метод")], None)
            .unwrap();
        // No usable term -> empty result, never an FTS5 syntax error.
        assert!(store.text_search("()", 10, None).unwrap().is_empty());
        assert!(store.text_search("   ", 10, None).unwrap().is_empty());
    }

    #[test]
    fn fts_reindex_updates_index() {
        let mut store = Store::in_memory().unwrap();
        let hash1 = blake3::hash(b"v1");
        let hash2 = blake3::hash(b"v2");

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash1.as_bytes(),
                &[sample_chunk("Старая")],
                None,
            )
            .unwrap();
        assert_eq!(store.text_search("Старая", 10, None).unwrap().len(), 1);

        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash2.as_bytes(),
                &[sample_chunk("Новая")],
                None,
            )
            .unwrap();

        assert_eq!(store.text_search("Старая", 10, None).unwrap().len(), 0);
        assert_eq!(store.text_search("Новая", 10, None).unwrap().len(), 1);
    }

    #[test]
    fn fts_remove_file_cleans_index() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"test");
        store
            .reindex_file(
                CONFIGURATION_ROOT_ID,
                "test.bsl",
                hash.as_bytes(),
                &[sample_chunk("Удаляемая")],
                None,
            )
            .unwrap();
        assert_eq!(store.text_search("Удаляемая", 10, None).unwrap().len(), 1);

        store.remove_file(CONFIGURATION_ROOT_ID, "test.bsl", "code").unwrap();
        assert_eq!(store.text_search("Удаляемая", 10, None).unwrap().len(), 0);
    }

    /// The per-file counts are the loaded rows counted: two code files with different
    /// chunk counts and a platform document the collection filter leaves out.
    #[test]
    fn count_indexed_documents_by_file_matches_the_loaded_rows() {
        let mut store = Store::in_memory().unwrap();
        let one = crate::Chunker::chunk("Процедура Код()\nКонецПроцедуры");
        let two = crate::Chunker::chunk(
            "Процедура Первая()\nКонецПроцедуры\n\nПроцедура Вторая()\nКонецПроцедуры",
        );
        store.reindex_file(CONFIGURATION_ROOT_ID, "A.bsl", b"hash-a", &one, None).unwrap();
        store.reindex_file(CONFIGURATION_ROOT_ID, "B.bsl", b"hash-b", &two, None).unwrap();
        store
            .reindex_documents(
                "platform",
                "platform://docs",
                b"hash-docs",
                &[crate::Document {
                    title: "Строка".to_owned(),
                    body: "Описание".to_owned(),
                    kind: "type".to_owned(),
                }],
                None,
            )
            .unwrap();

        let loaded = store.load_indexed_documents(Some("code")).unwrap();
        let mut expected: std::collections::HashMap<crate::DocumentPath, usize> =
            Default::default();
        for document in &loaded {
            *expected.entry(document.document_path()).or_default() += 1;
        }
        let counted: std::collections::HashMap<crate::DocumentPath, usize> =
            store.count_indexed_documents_by_file("code", None).unwrap().into_iter().collect();

        assert_eq!(counted, expected);
        assert_eq!(counted.len(), 2, "two code files, no platform row");
        assert!(
            counted.values().any(|count| *count > 1),
            "the control: at least one file holds more than one document"
        );
    }

    #[test]
    fn load_indexed_documents_filters_by_collection() {
        let mut store = Store::in_memory().unwrap();
        let code = crate::Chunker::chunk("Процедура Код()\nКонецПроцедуры");
        store.reindex_file(CONFIGURATION_ROOT_ID, "A.bsl", b"hash-a", &code, None).unwrap();
        store
            .reindex_documents(
                "platform",
                "platform://docs",
                b"hash-docs",
                &[crate::Document {
                    title: "Строка".to_owned(),
                    body: "Описание".to_owned(),
                    kind: "type".to_owned(),
                }],
                None,
            )
            .unwrap();

        let code_docs = store.load_indexed_documents(Some("code")).unwrap();
        let platform_docs = store.load_indexed_documents(Some("platform")).unwrap();

        assert_eq!(code_docs.len(), 1);
        assert_eq!(code_docs[0].collection, "code");
        assert_eq!(platform_docs.len(), 1);
        assert_eq!(platform_docs[0].collection, "platform");
    }

    #[test]
    fn baseline_manifest_roundtrip() {
        let store = Store::in_memory().unwrap();
        assert!(store.load_baseline_manifest().unwrap().is_none());
        assert!(store.load_baseline_manifest_fingerprints("code").unwrap().is_none());

        let manifest = crate::WorkspaceBaselineManifest {
            snapshot_id: "snap-123".to_owned(),
            snapshot_fingerprint: Some("fp-abc".to_owned()),
            files: vec![
                crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "src/A.bsl".to_owned(),
                    file_fingerprint: "fp-a".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-a".to_owned(),
                },
                crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "src/B.bsl".to_owned(),
                    file_fingerprint: "fp-b".to_owned(),
                    document_count: 2,
                    file_object_id: "obj-b".to_owned(),
                },
            ],
        };
        store.save_baseline_manifest(&manifest).unwrap();

        let record = store.load_baseline_manifest().unwrap().unwrap();
        assert_eq!(record.snapshot_id, "snap-123");
        assert_eq!(record.fingerprint, Some("fp-abc".to_owned()));
        assert_eq!(record.manifest_files, 2);

        let fingerprints = store.load_baseline_manifest_fingerprints("code").unwrap().unwrap();
        assert_eq!(fingerprints.len(), 2);
        assert_eq!(
            fingerprints.get(&FileKey::configuration("src/A.bsl")).map(String::as_str),
            Some("fp-a")
        );
        assert_eq!(
            fingerprints.get(&FileKey::configuration("src/B.bsl")).map(String::as_str),
            Some("fp-b")
        );

        store.clear_baseline_manifest().unwrap();
        assert!(store.load_baseline_manifest().unwrap().is_none());
        assert!(store.load_baseline_manifest_fingerprints("code").unwrap().is_none());
    }

    #[test]
    fn coherent_baseline_manifest_rejects_header_without_matching_file_rows() {
        let store = Store::in_memory().unwrap();
        assert!(store.load_coherent_baseline_manifest().unwrap().is_none());

        let manifest = crate::WorkspaceBaselineManifest {
            snapshot_id: "snap-123".to_owned(),
            snapshot_fingerprint: Some("fp-abc".to_owned()),
            files: vec![
                crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "src/A.bsl".to_owned(),
                    file_fingerprint: "fp-a".to_owned(),
                    document_count: 1,
                    file_object_id: "obj-a".to_owned(),
                },
                crate::BaselineManifestFile {
                    root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
                    collection: "code".to_owned(),
                    path: "src/B.bsl".to_owned(),
                    file_fingerprint: "fp-b".to_owned(),
                    document_count: 2,
                    file_object_id: "obj-b".to_owned(),
                },
            ],
        };
        store.save_baseline_manifest(&manifest).unwrap();

        let record = store.load_coherent_baseline_manifest().unwrap().unwrap();
        assert_eq!(record.snapshot_id, "snap-123");
        assert_eq!(record.manifest_files, 2);

        // A file row lost underneath an intact header (older binaries cleared the two
        // tables non-transactionally) must disqualify the record even though the plain
        // header read still succeeds.
        store
            .conn
            .execute("DELETE FROM baseline_manifest_files WHERE path = 'src/B.bsl'", [])
            .unwrap();
        assert!(store.load_baseline_manifest().unwrap().is_some());
        assert!(store.load_coherent_baseline_manifest().unwrap().is_none());
    }

    #[test]
    fn overlay_file_with_chunks_roundtrip() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"overlay content");
        let chunks = vec![sample_chunk("OverlayProc")];

        store
            .upsert_overlay_file_with_chunks(
                CONFIGURATION_ROOT_ID,
                "src/Overlay.bsl",
                hash.as_bytes(),
                "code",
                &chunks,
                None,
            )
            .unwrap();

        assert_eq!(store.overlay_file_count("code").unwrap(), 1);
        assert_eq!(store.overlay_chunk_count("code").unwrap(), 1);

        let results = store.overlay_text_search("OverlayProc", 10, Some("code")).unwrap();
        assert_eq!(results.len(), 1);

        store.remove_overlay_file(CONFIGURATION_ROOT_ID, "src/Overlay.bsl").unwrap();
        assert_eq!(store.overlay_file_count("code").unwrap(), 0);
        assert_eq!(store.overlay_chunk_count("code").unwrap(), 0);
        assert_eq!(store.overlay_text_search("OverlayProc", 10, Some("code")).unwrap().len(), 0);
    }

    #[test]
    fn clear_overlay_state_removes_all() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"overlay");
        store
            .upsert_overlay_file_with_chunks(
                CONFIGURATION_ROOT_ID,
                "src/A.bsl",
                hash.as_bytes(),
                "code",
                &[sample_chunk("ProcA")],
                None,
            )
            .unwrap();
        store.clear_overlay_state("code").unwrap();
        assert_eq!(store.overlay_file_count("code").unwrap(), 0);
        assert_eq!(store.overlay_chunk_count("code").unwrap(), 0);
    }

    #[test]
    fn overlay_embeddings_roundtrip() {
        let mut store = Store::in_memory().unwrap();
        let hash = blake3::hash(b"overlay");
        let embedding = vec![0.1f32, 0.2, 0.3, 0.4];
        store
            .upsert_overlay_file_with_chunks(
                CONFIGURATION_ROOT_ID,
                "src/Emb.bsl",
                hash.as_bytes(),
                "code",
                &[sample_chunk("EmbProc")],
                Some(std::slice::from_ref(&embedding)),
            )
            .unwrap();

        let loaded = store.load_overlay_embeddings(4).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].1, embedding);
    }

    #[test]
    fn reindex_persists_and_loads_graph_context() {
        let mut store = Store::in_memory().unwrap();
        store
            .reindex_file_with_context(
                CONFIGURATION_ROOT_ID,
                "A.bsl",
                b"h",
                &[sample_chunk("Делать")],
                None,
                Some(&[Some("Dispatch: server | сервер\nCalls: Иная\n".to_owned())]),
            )
            .unwrap();
        let docs = store.load_indexed_documents(Some("code")).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].graph_context.as_deref(),
            Some("Dispatch: server | сервер\nCalls: Иная\n")
        );

        // A chunk indexed without context round-trips as `None`.
        store
            .reindex_file(CONFIGURATION_ROOT_ID, "B.bsl", b"h2", &[sample_chunk("Плейн")], None)
            .unwrap();
        let b = store
            .load_indexed_documents(Some("code"))
            .unwrap()
            .into_iter()
            .find(|d| d.path == "B.bsl")
            .unwrap();
        assert_eq!(b.graph_context, None);
    }

    #[test]
    fn embed_text_version_bump_clears_file_hashes() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "A.bsl",
                    b"realhash",
                    &[sample_chunk("Делать")],
                    None,
                )
                .unwrap();
            assert_eq!(
                store.file_hash(CONFIGURATION_ROOT_ID, "A.bsl").unwrap().unwrap(),
                b"realhash"
            );
            // Simulate a database written by an older embed-text format.
            store.conn.pragma_update(None, "user_version", 0i64).unwrap();
        }
        // Reopening with a version mismatch clears the hash, so the next index
        // re-embeds the file under the current format instead of keeping a stale vector.
        let store = Store::open(&path).unwrap();
        assert!(
            store.file_hash(CONFIGURATION_ROOT_ID, "A.bsl").unwrap().unwrap().is_empty(),
            "file hash cleared to force re-embed"
        );

        // A second open at the same version is a no-op (does not re-clear).
        let store = Store::open(&path).unwrap();
        assert!(store.file_hash(CONFIGURATION_ROOT_ID, "A.bsl").unwrap().unwrap().is_empty());
    }

    #[test]
    fn open_stamps_current_schema_version() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("s.db");
        let store = Store::open(&path).unwrap();
        let stored = Store::stored_schema_version(&store.conn).unwrap();
        assert_eq!(stored, Some(SCHEMA_VERSION));
    }

    #[test]
    fn schema_version_bump_wipes_derived_cache() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "A.bsl",
                    b"realhash",
                    &[sample_chunk("Делать")],
                    None,
                )
                .unwrap();
            assert_eq!(store.file_count().unwrap(), 1);
            assert_eq!(store.chunk_count().unwrap(), 1);
            // Simulate a database written under an older structural schema.
            store
                .conn
                .execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
                    params![(SCHEMA_VERSION - 1).to_string()],
                )
                .unwrap();
        }
        // Reopening with a structural-version mismatch wipes the cache and rebuilds the
        // current schema; the rows are gone and the version is stamped current.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.file_count().unwrap(), 0);
        assert_eq!(store.chunk_count().unwrap(), 0);
        assert_eq!(Store::stored_schema_version(&store.conn).unwrap(), Some(SCHEMA_VERSION));
    }

    #[test]
    fn a_root_transition_retracts_every_persistent_key_carrier() {
        let mut store = Store::in_memory().unwrap();
        let key = FileKey::new("removed-root", "Module.bsl");
        store.upsert_file(&key.root_id, &key.path, b"hash", "code").unwrap();
        store
            .upsert_overlay_file_with_chunks(
                &key.root_id,
                &key.path,
                b"overlay",
                "code",
                &[sample_chunk("Overlay")],
                None,
            )
            .unwrap();
        store.mark_context_dirty("code", &key.root_id, &key.path).unwrap();
        store
            .save_overlay_fingerprint_cache(
                "snapshot",
                &HashMap::from([(
                    key.clone(),
                    PersistedFingerprint {
                        file_size: 1,
                        file_mtime_secs: 2,
                        file_mtime_nanos: 3,
                        content_fingerprint: "fingerprint".to_owned(),
                        canonical: "/removed/Module.bsl".to_owned(),
                    },
                )]),
            )
            .unwrap();

        let changed_root_ids = HashSet::from([key.root_id.clone()]);
        assert!(store
            .apply_workspace_roots_transition(
                WorkspaceStoreTransition {
                    changed_root_ids: &changed_root_ids,
                    cleanup: &HashSet::new(),
                    upserts: &[],
                    token_layout_claim: None,
                },
                &mut || ControlFlow::Continue(()),
            )
            .unwrap()
            .is_continue());

        assert!(store.file_hash(&key.root_id, &key.path).unwrap().is_none());
        assert_eq!(store.overlay_file_count("code").unwrap(), 0);
        assert!(!store.context_dirty_paths("code").unwrap().contains(&key));
        assert!(!store.overlay_fingerprint_keys().unwrap().contains(&key));
    }

    #[test]
    fn pre_versioning_database_is_kept_and_stamped() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let path = dir.path().join("s.db");
        {
            let mut store = Store::open(&path).unwrap();
            store
                .reindex_file(
                    CONFIGURATION_ROOT_ID,
                    "A.bsl",
                    b"realhash",
                    &[sample_chunk("Делать")],
                    None,
                )
                .unwrap();
            // Simulate a database created before schema versioning existed.
            store.conn.execute("DELETE FROM meta WHERE key = 'schema_version'", []).unwrap();
        }
        // A missing version row is treated as already-current: the data survives and the
        // version is stamped, so existing workspaces are not force-reindexed on upgrade.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.file_count().unwrap(), 1);
        assert_eq!(Store::stored_schema_version(&store.conn).unwrap(), Some(SCHEMA_VERSION));
    }
    mod lifecycle_tests {
        use super::*;
        use serde_json::Value;
        use std::sync::{Arc, Mutex};

        /// Bound of a wait for an event that a regression would never deliver; a hang
        /// watchdog, not a latency measure.
        const HANG_WATCHDOG: std::time::Duration =
            test_utils::wait::hang_guard(std::time::Duration::from_secs(60));

        #[test]
        fn in_memory_generation_initialization_does_not_remove_disk_artifacts() {
            let store = Store::in_memory().unwrap();
            store.conn.execute("DELETE FROM meta WHERE key = 'embedding_generation'", []).unwrap();
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            let sidecar = dir.path().join("search.db.usearch.json");
            std::fs::write(&sidecar, b"unrelated artifact").unwrap();
            Store::ensure_embedding_generation(&store.conn, &path).unwrap();
            assert_eq!(store.embedding_generation().unwrap(), 0);
            assert_eq!(std::fs::read(sidecar).unwrap(), b"unrelated artifact");
        }

        fn capture(f: impl FnOnce()) -> Vec<Value> {
            capture_level(f, tracing_subscriber::filter::LevelFilter::TRACE)
        }

        fn capture_level(
            f: impl FnOnce(),
            level: tracing_subscriber::filter::LevelFilter,
        ) -> Vec<Value> {
            use tracing_subscriber::prelude::*;
            struct Capture(Arc<Mutex<Vec<Value>>>);
            impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
                fn on_event(
                    &self,
                    event: &tracing::Event<'_>,
                    _: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    struct Visitor<'a>(&'a mut Vec<Value>);
                    impl tracing::field::Visit for Visitor<'_> {
                        fn record_debug(
                            &mut self,
                            _: &tracing::field::Field,
                            _: &dyn std::fmt::Debug,
                        ) {
                        }
                        fn record_str(&mut self, field: &tracing::field::Field, text: &str) {
                            if field.name() == "record" {
                                self.0.push(serde_json::from_str(text).unwrap());
                            }
                        }
                    }
                    if event.metadata().target() == crate::lifecycle::TARGET {
                        event.record(&mut Visitor(&mut self.0.lock().unwrap()));
                    }
                }
            }
            let records = Arc::new(Mutex::new(Vec::new()));
            crate::lifecycle::test_with_subscriber(
                tracing_subscriber::registry().with(Capture(records.clone()).with_filter(level)),
                f,
            );
            // tracing-core briefly upgrades every registered dispatcher while another test thread
            // registers a callsite, so the subscriber may still be shared here; take the records.
            let taken = std::mem::take(&mut *records.lock().unwrap());
            taken
        }

        fn mixed(store: &mut Store, root: &str, path: &str) -> i64 {
            store
                .reindex_file(
                    root,
                    path,
                    b"hash",
                    &[sample_chunk("A"), sample_chunk("B")],
                    Some(&[vec![1.0]]),
                )
                .unwrap()
        }
        fn committed(records: &[Value]) -> &Value {
            records
                .iter()
                .rev()
                .find(|r| r["kind"] == "mutation" && r["outcome"] == "committed")
                .expect("committed mutation")
        }
        fn assert_count(record: &Value, field: &str, count: u64) {
            assert_eq!(record["counts"][field], count, "{record}");
        }

        fn replace_with_pending_chunks(store: &Store, chunk: &Chunk, model: &str) {
            let mut checkpoint = || ControlFlow::Continue(());
            assert!(matches!(
                store
                    .reindex_file_in_collection_checkpointed_with_source_spans(
                        CONFIGURATION_ROOT_ID,
                        "Module.bsl",
                        b"replacement",
                        "code",
                        std::slice::from_ref(chunk),
                        None,
                        None,
                        Some((model, 3)),
                        None,
                        &[],
                        &mut checkpoint,
                    )
                    .unwrap(),
                ControlFlow::Continue(_)
            ));
        }

        fn seed_profiled_old_chunk(store: &mut Store, model: &str) {
            let old = sample_chunk("Old method");
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"old",
                    std::slice::from_ref(&old),
                    Some(&[vec![0.25_f32, 0.5, 0.75]]),
                    None,
                    model,
                    3,
                )
                .unwrap();
        }

        fn semantic_key(chunk: &Chunk) -> String {
            crate::document::semantic_key_from_parts(
                "Module.bsl",
                chunk.kind.label(),
                &chunk.name,
                "",
                &chunk.text,
            )
        }

        #[test]
        fn replacement_transfers_overlay_cache_hits_and_clears_resolved_misses() {
            let model = "overlay-reuse-model";
            let target = sample_chunk("New method");
            let key = semantic_key(&target);
            let vector = vec![0.125_f32, 0.5, 0.875];
            let mut store = Store::in_memory().unwrap();
            seed_profiled_old_chunk(&mut store, model);
            store
                .save_overlay_embedding_cache(model, 3, &HashMap::from([(key, vector.clone())]))
                .unwrap();

            let records = capture(|| replace_with_pending_chunks(&store, &target, model));
            let first = committed(&records);
            assert_count(first, "sqlite_vectors_transferred", 1);
            assert_count(first, "embeddings_written", 0);
            assert_count(first, "reuse_misses_payload", 0);
            assert_count(first, "reuse_misses_pending", 0);
            assert!(store.load_pending_embedding_documents("code").unwrap().is_empty());
            assert_eq!(store.load_all_embeddings(3).unwrap()[0].1, vector);

            // A same-key NULL source is classified as pending before fallback. The cache hit
            // resolves that debt, so the committed replacement reports neither a pending nor
            // payload miss and transfers the already-paid vector again.
            store
                .conn
                .execute(
                    "UPDATE chunks SET embedding = NULL
                     WHERE file_id = (SELECT id FROM files WHERE root_id = ?1 AND path = ?2)",
                    params![CONFIGURATION_ROOT_ID, "Module.bsl"],
                )
                .unwrap();
            let records = capture(|| replace_with_pending_chunks(&store, &target, model));
            let second = committed(&records);
            assert_count(second, "sqlite_vectors_transferred", 1);
            assert_count(second, "embeddings_written", 0);
            assert_count(second, "reuse_misses_payload", 0);
            assert_count(second, "reuse_misses_pending", 0);
            assert!(store.load_pending_embedding_documents("code").unwrap().is_empty());
            assert_eq!(store.load_all_embeddings(3).unwrap()[0].1, vector);
        }

        #[test]
        fn replacement_rejects_overlay_cache_profile_and_invalid_vectors() {
            let model = "overlay-reuse-current";
            let target = sample_chunk("New method");
            let key = semantic_key(&target);

            for bad_cache in ["wrong_model", "wrong_dimension", "non_finite"] {
                let mut store = Store::in_memory().unwrap();
                seed_profiled_old_chunk(&mut store, model);
                match bad_cache {
                    "wrong_model" => {
                        let blob: Vec<u8> = [0.125_f32, 0.5, 0.875]
                            .into_iter()
                            .flat_map(f32::to_le_bytes)
                            .collect();
                        store
                            .conn
                            .execute(
                                "INSERT INTO overlay_embedding_cache
                                 (embedding_key, model_id, dimension, embedding)
                                 VALUES (?1, 'other-model', 3, ?2)",
                                params![key, blob],
                            )
                            .unwrap();
                    }
                    "wrong_dimension" => {
                        store
                            .save_overlay_embedding_cache(
                                model,
                                3,
                                &HashMap::from([(key.clone(), vec![0.25_f32, 0.75])]),
                            )
                            .unwrap();
                    }
                    _ => {
                        store
                            .save_overlay_embedding_cache(
                                model,
                                3,
                                &HashMap::from([(key.clone(), vec![f32::NAN, 0.5_f32, 0.75])]),
                            )
                            .unwrap();
                    }
                }

                let records = capture(|| replace_with_pending_chunks(&store, &target, model));
                let mutation = committed(&records);
                assert_count(mutation, "sqlite_vectors_transferred", 0);
                assert_count(mutation, "embeddings_written", 0);
                assert_count(mutation, "reuse_misses_payload", 1);
                assert_count(mutation, "reuse_misses_pending", 0);
                assert_eq!(store.load_pending_embedding_documents("code").unwrap().len(), 1);
                assert!(store.load_all_embeddings(3).unwrap().is_empty());
            }
        }

        #[test]
        fn overlay_cache_save_bounds_info_and_retains_prior_autocommits() {
            let store = Store::in_memory().unwrap();
            let entries: HashMap<_, _> = (0..129).map(|i| (i.to_string(), vec![1.0])).collect();
            let records = capture_level(
                || store.save_overlay_embedding_cache("model", 1, &entries).unwrap(),
                tracing_subscriber::filter::LevelFilter::INFO,
            );
            let summaries: Vec<_> =
                records.iter().filter(|r| r["kind"] == "embedding_pass").collect();
            let intents: Vec<_> = summaries.iter().filter(|r| r["outcome"] == "started").collect();
            // The one-second summary timer may add flushes on top of the size limit; every
            // flush is followed by the next interval's intent.
            let progress = summaries.iter().filter(|r| r["outcome"] == "progress").count();
            assert_eq!(intents.len(), 1 + progress, "{summaries:?}");
            let files: u64 = summaries
                .iter()
                .filter(|r| r["outcome"] != "started")
                .map(|r| r["files"].as_u64().unwrap())
                .sum();
            assert_eq!(files, 129, "{summaries:?}");
            if cfg!(timing_contract) {
                assert_eq!(records.len(), 4);
                assert_eq!(summaries.len(), 4);
                assert_eq!(intents.len(), 2);
            }
            assert!(intents.iter().all(|r| r["counts"]["embeddings_written"] == 0
                && r["counts"]["sqlite_vectors_removed"] == 0));
            assert_eq!(summaries.last().unwrap()["committed_totals"]["embeddings_written"], 129);
            assert!(records
                .iter()
                .filter(|r| r["kind"] == "mutation")
                .all(|r| r["parent_operation_id"].is_number()));
            store.conn.execute("DELETE FROM overlay_embedding_cache", []).unwrap();
            store.conn.execute_batch("CREATE TRIGGER reject_second BEFORE INSERT ON overlay_embedding_cache WHEN (SELECT COUNT(*) FROM overlay_embedding_cache) >= 1 BEGIN SELECT RAISE(ABORT, 'fixture'); END;").unwrap();
            let records = capture(|| {
                assert!(store.save_overlay_embedding_cache("model", 1, &entries).is_err())
            });
            let terminal = records.last().unwrap();
            assert_eq!(terminal["outcome"], "failed");
            assert_eq!(terminal["committed_totals"]["embeddings_written"], 1);
        }

        #[test]
        fn failed_observer_registration_keeps_original_null_updates() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let ids: Vec<_> =
                store.load_all_embeddings(1).unwrap().into_iter().map(|(id, _)| id).collect();
            // SQLite rejects function replacement while a statement is executing.
            let mut statement = store.conn.prepare("SELECT id FROM chunks").unwrap();
            let mut rows = statement.query([]).unwrap();
            assert!(rows.next().unwrap().is_some());
            store.register_clear_observer();
            assert!(!store.clear_observer_enabled.load(Ordering::Relaxed));
            drop(rows);
            drop(statement);
            store.conn.remove_function("bsl_observe_clear", 1).unwrap();
            let generation = store.embedding_generation().unwrap();
            let records = capture(|| store.clear_chunk_embedding(ids[0]).unwrap());
            assert!(committed(&records)["counts"]["sqlite_vectors_removed"].is_null());
            assert_eq!(store.embedding_generation().unwrap(), generation + 1);
            store.set_chunk_embedding(ids[0], &[1.0]).unwrap();
            let records = capture(|| {
                assert!(matches!(
                    store.apply_context_refresh_batch(
                        &[ContextRefreshMutation::Update {
                            chunk_id: ids[0],
                            graph_context: Some("context".into())
                        }],
                        &mut || ControlFlow::Continue(()),
                    ),
                    ControlFlow::Continue(Ok((0, 1, 0)))
                ));
            });
            assert!(committed(&records)["counts"]["sqlite_vectors_removed"].is_null());
            assert!(store.load_all_embeddings(1).unwrap().is_empty());
        }

        #[test]
        fn replacement_and_cascade_count_non_null_children_once() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let records = capture(|| {
                mixed(&mut store, "", "a");
            });
            assert_eq!(records.iter().filter(|r| r["outcome"] == "committed").count(), 1);
            assert_count(committed(&records), "sqlite_vectors_removed", 1);
            assert_count(committed(&records), "embeddings_written", 1);
            let records = capture(|| store.remove_file("", "a", "code").unwrap());
            assert_count(committed(&records), "sqlite_vectors_removed", 1);
            assert_eq!(store.chunk_count().unwrap(), 0);
        }

        #[test]
        fn context_observer_preserves_matched_rows_generation_and_rollback() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let ids = store.chunk_ids_for_file("code", "", "a").unwrap();
            let mutations: Vec<_> = ids
                .iter()
                .chain(ids.iter())
                .map(|id| ContextRefreshMutation::Update {
                    chunk_id: *id,
                    graph_context: Some("context".into()),
                })
                .collect();
            let generation = store.embedding_generation().unwrap();
            let records = capture(|| {
                let outcome = store
                    .apply_context_refresh_batch(&mutations, &mut || ControlFlow::Continue(()));
                assert_eq!(outcome.continue_value().unwrap().unwrap(), (0, 4, 0));
            });
            assert_count(committed(&records), "sqlite_vectors_removed", 1);
            assert_eq!(store.embedding_generation().unwrap(), generation + 4);
            store.set_chunk_embedding(ids[0], &[1.0]).unwrap();
            let generation = store.embedding_generation().unwrap();
            let mut polls = 0;
            let records = capture(|| {
                assert!(store
                    .apply_context_refresh_batch(&mutations, &mut || {
                        polls += 1;
                        if polls == 2 {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    })
                    .is_break())
            });
            let cancelled = records.iter().find(|r| r["outcome"] == "cancelled").unwrap();
            assert_count(cancelled, "sqlite_vectors_removed", 0);
            assert_eq!(store.embedding_generation().unwrap(), generation);
            assert_eq!(store.load_all_embeddings(1).unwrap().len(), 1);
        }

        #[test]
        fn cancelled_replacement_has_zero_committed_loss_and_keeps_generation() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let generation = store.embedding_generation().unwrap();
            let mut polls = 0;
            let records = capture(|| {
                assert!(store
                    .reindex_file_in_collection_checkpointed(
                        "",
                        "a",
                        b"next",
                        "code",
                        &[sample_chunk("C")],
                        None,
                        None,
                        None,
                        &mut || {
                            polls += 1;
                            if polls == 2 {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        }
                    )
                    .unwrap()
                    .is_break())
            });
            let cancelled = records.iter().find(|r| r["outcome"] == "cancelled").unwrap();
            assert_count(cancelled, "sqlite_vectors_removed", 0);
            assert_eq!(store.embedding_generation().unwrap(), generation);
            assert_eq!(store.load_all_embeddings(1).unwrap().len(), 1);
        }

        #[test]
        fn failed_cascade_never_claims_committed_loss() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            store.conn.execute_batch("CREATE TEMP TRIGGER reject_delete BEFORE DELETE ON files BEGIN SELECT RAISE(ABORT, 'test'); END;").unwrap();
            let records = capture(|| assert!(store.remove_file("", "a", "code").is_err()));
            assert!(!records.iter().any(|r| r["outcome"] == "committed"));
            assert_eq!(records.last().unwrap()["outcome"], "unknown");
            assert_eq!(store.load_all_embeddings(1).unwrap().len(), 1);
        }

        #[test]
        fn failed_commit_keeps_rows_and_reports_unknown_not_committed_loss() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let generation = store.embedding_generation().unwrap();
            store
                .conn
                .execute_batch(
                    "CREATE TABLE commit_guard (
                    file_id INTEGER REFERENCES files(id) DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TEMP TRIGGER defer_delete_failure BEFORE DELETE ON files BEGIN
                    INSERT INTO commit_guard VALUES (OLD.id);
                 END;",
                )
                .unwrap();
            let records = capture(|| {
                // The insert and delete statements succeed: the deferred constraint
                // rejects only COMMIT, after all destructive SQL has run.
                let error = store.remove_file("", "a", "code").unwrap_err();
                assert!(
                    matches!(error, SearchError::Sqlite(rusqlite::Error::SqliteFailure(code, _))
                    if code.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY)
                );
            });
            assert!(!records.iter().any(|r| r["outcome"] == "committed"));
            let terminal = records.last().unwrap();
            assert_eq!(terminal["outcome"], "unknown");
            assert_eq!(terminal["count_quality"], "unavailable");
            assert!(terminal["counts"]["sqlite_vectors_removed"].is_null());
            assert!(store.conn.is_autocommit());
            assert_eq!(store.embedding_generation().unwrap(), generation);
            assert_eq!(store.load_all_embeddings(1).unwrap().len(), 1);
            assert_eq!(store.file_count().unwrap(), 1);
            assert_eq!(
                store
                    .conn
                    .query_row("SELECT COUNT(*) FROM commit_guard", [], |row| row.get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }

        #[test]
        fn repeated_root_cleanup_counts_each_baseline_and_overlay_vector_once() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "root", "a");
            store
                .upsert_overlay_file_with_chunks(
                    "root",
                    "a",
                    b"h",
                    "code",
                    &[sample_chunk("A"), sample_chunk("B")],
                    Some(&[vec![1.0]]),
                )
                .unwrap();
            let roots = HashSet::from(["root".to_owned()]);
            let keys = HashSet::from([FileKey::new("root", "a")]);
            let records = capture(|| {
                assert!(store
                    .apply_workspace_roots_transition(
                        WorkspaceStoreTransition {
                            changed_root_ids: &roots,
                            cleanup: &keys,
                            upserts: &[],
                            token_layout_claim: None,
                        },
                        &mut || ControlFlow::Continue(())
                    )
                    .unwrap()
                    .is_continue());
            });
            assert_count(committed(&records), "sqlite_vectors_removed", 1);
            assert_count(committed(&records), "overlay_vectors_removed", 1);
            assert_count(committed(&records), "overlay_cache_entries_removed", 0);
        }

        #[test]
        fn hash_only_cache_only_and_structural_reset_are_distinct() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let records = capture(|| {
                assert_eq!(store.clear_file_hashes("code").unwrap(), 1);
            });
            assert_count(committed(&records), "hashes_cleared", 1);
            assert_count(committed(&records), "sqlite_vectors_removed", 0);
            store
                .save_overlay_embedding_cache("m", 1, &HashMap::from([("v".into(), vec![1.0])]))
                .unwrap();
            let records = capture(|| store.clear_overlay_embedding_cache().unwrap());
            assert_count(committed(&records), "overlay_cache_entries_removed", 1);
            assert_count(committed(&records), "sqlite_vectors_removed", 0);
            store
                .save_overlay_embedding_cache("m", 1, &HashMap::from([("v".into(), vec![1.0])]))
                .unwrap();
            store
                .upsert_overlay_file_with_chunks(
                    "",
                    "a",
                    b"h",
                    "code",
                    &[sample_chunk("A")],
                    Some(&[vec![1.0]]),
                )
                .unwrap();
            store
                .conn
                .execute("UPDATE meta SET value = '999' WHERE key = 'schema_version'", [])
                .unwrap();
            let records = capture(|| store.migrate_structural_schema().unwrap());
            assert_count(committed(&records), "sqlite_vectors_removed", 1);
            assert_count(committed(&records), "overlay_vectors_removed", 1);
            assert_count(committed(&records), "overlay_cache_entries_removed", 1);
            assert_eq!(committed(&records)["version_kind"], "schema");
            assert_eq!(committed(&records)["from_version"], 999);
            assert_eq!(committed(&records)["to_version"], SCHEMA_VERSION);
            store.conn.pragma_update(None, "user_version", 999).unwrap();
            let records = capture(|| {
                assert!(store
                    .migrate_embed_text_version_checkpointed(&mut || ControlFlow::Continue(()))
                    .unwrap()
                    .is_continue());
            });
            assert_eq!(committed(&records)["version_kind"], "embed_text");
            assert_eq!(committed(&records)["from_version"], 999);
            assert_eq!(committed(&records)["to_version"], EMBED_TEXT_VERSION);
        }

        #[test]
        fn dormant_autocommit_preimage_is_explicitly_unavailable() {
            let mut store = Store::in_memory().unwrap();
            let file = mixed(&mut store, "", "a");
            let records = capture(|| store.delete_chunks_for_file(file).unwrap());
            assert!(committed(&records)["counts"]["sqlite_vectors_removed"].is_null());
            assert_eq!(committed(&records)["count_quality"], "unavailable");
        }

        #[test]
        fn reference_fingerprint_noop_never_counts_replacement() {
            let mut store = Store::in_memory().unwrap();
            let records = capture(|| {
                store
                    .replace_reference_collection_if_stale("platform", "p", "fp", &[], None)
                    .unwrap();
                assert!(
                    !store
                        .replace_reference_collection_if_stale("platform", "p", "fp", &[], None)
                        .unwrap()
                        .written
                );
            });
            let noop = records.iter().find(|r| r["outcome"] == "no_op").unwrap();
            assert_count(noop, "sqlite_vectors_removed", 0);
            assert_eq!(records.iter().filter(|r| r["outcome"] == "committed").count(), 1);
        }
        #[test]
        fn preserving_root_migration_and_legacy_cache_report_separate_losses() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            write_pre_root_id_store(&path);
            let records = capture(|| {
                Store::open(&path).unwrap();
            });
            let preserved = records
                .iter()
                .find(|r| r["reason"] == "root_transition" && r["outcome"] == "committed")
                .unwrap();
            assert_count(preserved, "sqlite_vectors_removed", 0);
            assert_eq!(preserved["kind"], "root_key_migration");
            assert!(preserved["from_version"].is_null());
            assert_eq!(preserved["to_version"], SCHEMA_VERSION);
            let store = Store::in_memory().unwrap();
            store.conn.execute_batch("DROP TABLE overlay_embedding_cache; CREATE TABLE overlay_embedding_cache(content_hash TEXT, embedding BLOB); INSERT INTO overlay_embedding_cache VALUES ('old', x'00');").unwrap();
            let records = capture(|| store.migrate_structural_schema().unwrap());
            assert_count(committed(&records), "overlay_cache_entries_removed", 1);
            assert_count(committed(&records), "sqlite_vectors_removed", 0);
        }

        #[test]
        fn prior_embedding_commits_survive_later_statement_failure() {
            let mut store = Store::in_memory().unwrap();
            mixed(&mut store, "", "a");
            let ids = store.chunk_ids_for_file("code", "", "a").unwrap();
            let records = capture(|| {
                store.set_chunk_embeddings(&[(ids[1], vec![2.0])]).unwrap();
                store.conn.execute_batch("CREATE TEMP TRIGGER reject_embedding BEFORE UPDATE OF embedding ON chunks BEGIN SELECT RAISE(ABORT, 'test'); END;").unwrap();
                assert!(store.set_chunk_embeddings(&[(ids[0], vec![3.0])]).is_err());
            });
            assert_count(committed(&records), "embeddings_written", 1);
            assert_eq!(records.last().unwrap()["outcome"], "unknown");
            assert_eq!(store.load_all_embeddings(1).unwrap().len(), 2);
        }

        #[test]
        fn counter_failure_is_unavailable_and_does_not_change_writes() {
            let mut store = Store::in_memory().unwrap();
            let file = mixed(&mut store, "", "a");
            let mut count = Some(0);
            observe_count(&store.conn, "SELECT COUNT(*) FROM absent_table", [], &mut count);
            assert_eq!(count, None);
            store.delete_chunks_for_file(file).unwrap();
            assert_eq!(store.chunk_count().unwrap(), 0);
        }

        #[test]
        fn context_observer_matches_original_sql_with_competing_writer_and_rollback() {
            use std::sync::mpsc::{sync_channel, Receiver, SyncSender};

            thread_local! {
                static CONTENTION: std::cell::RefCell<Option<(SyncSender<()>, Receiver<()>)>> = const { std::cell::RefCell::new(None) };
            }
            fn release_after_peer_commit(_: i32) -> bool {
                CONTENTION.with(|slot| {
                    let Some((blocked, release)) = slot.borrow_mut().take() else {
                        return false;
                    };
                    blocked.send(()).is_ok() && release.recv_timeout(HANG_WATCHDOG).is_ok()
                })
            }

            for cancel in [false, true] {
                let mut control = None;
                for observe in [false, true] {
                    let dir = stdx::test_temp::tempdir().unwrap();
                    let path = dir.path().join("search.db");
                    let mut store = Store::open(&path).unwrap();
                    mixed(&mut store, "", "a");
                    let ids = store.chunk_ids_for_file("code", "", "a").unwrap();
                    let generation = store.embedding_generation().unwrap();
                    let peer = Store::open_existing(&path).unwrap();
                    let tx = peer.conn.unchecked_transaction().unwrap();
                    tx.execute(
                        "UPDATE chunks SET embedding = ?2 WHERE id = ?1",
                        params![ids[1], 2.0f32.to_le_bytes().as_slice()],
                    )
                    .unwrap();
                    // Disable only telemetry to exercise the exact original NULL assignment.
                    store.clear_observer_enabled.store(observe, Ordering::Relaxed);
                    let (blocked_tx, blocked_rx) = sync_channel(1);
                    let (release_tx, release_rx) = sync_channel(1);
                    let worker = std::thread::spawn(move || {
                        CONTENTION.with(|slot| *slot.borrow_mut() = Some((blocked_tx, release_rx)));
                        store.conn.busy_handler(Some(release_after_peer_commit)).unwrap();
                        let changes: Vec<_> = ids
                            .iter()
                            .chain(ids.iter())
                            .map(|chunk_id| ContextRefreshMutation::Update {
                                chunk_id: *chunk_id,
                                graph_context: Some("updated".into()),
                            })
                            .collect();
                        let mut polls = 0;
                        let records = capture(|| {
                            let result = store.apply_context_refresh_batch(&changes, &mut || {
                                polls += 1;
                                if cancel && polls == 2 {
                                    ControlFlow::Break(())
                                } else {
                                    ControlFlow::Continue(())
                                }
                            });
                            if cancel {
                                assert!(result.is_break());
                            } else {
                                assert_eq!(result.continue_value().unwrap().unwrap(), (0, 4, 0));
                            }
                        });
                        let outcome = records
                            .iter()
                            .find(|r| {
                                r["outcome"] == if cancel { "cancelled" } else { "committed" }
                            })
                            .unwrap();
                        if cancel || observe {
                            assert_count(
                                outcome,
                                "sqlite_vectors_removed",
                                if cancel { 0 } else { 2 },
                            );
                        } else {
                            assert!(outcome["counts"]["sqlite_vectors_removed"].is_null());
                        }
                        (
                            store.embedding_generation().unwrap() - generation,
                            store.load_all_embeddings(1).unwrap(),
                            store.chunks_with_context_for_file("code", "", "a").unwrap(),
                        )
                    });
                    // This notification comes from SQLite's busy handler, proving overlap.
                    blocked_rx.recv_timeout(HANG_WATCHDOG).unwrap();
                    tx.commit().unwrap();
                    release_tx.send(()).unwrap();
                    let actual = worker.join().unwrap();
                    assert_eq!(actual.0, if cancel { 1 } else { 5 });
                    assert_eq!(actual.1.len(), if cancel { 2 } else { 0 });
                    if let Some(expected) = &control {
                        assert_eq!(&actual, expected);
                    } else {
                        control = Some(actual);
                    }
                }
            }
        }
        #[test]
        fn schema_reset_counts_cache_entries_even_without_readable_vectors() {
            let store = Store::in_memory().unwrap();
            store.conn.execute_batch("DROP TABLE overlay_embedding_cache; CREATE TABLE overlay_embedding_cache(legacy_value BLOB); INSERT INTO overlay_embedding_cache VALUES (NULL); UPDATE meta SET value = '999' WHERE key = 'schema_version';").unwrap();
            let records = capture(|| store.migrate_structural_schema().unwrap());
            assert_count(committed(&records), "overlay_cache_entries_removed", 1);
            assert_count(committed(&records), "sqlite_vectors_removed", 0);
        }
    }

    /// What a reopen owes a store the restart finds: its rows and vectors when the structural
    /// schema is current, a visible and atomic reset when it is not, and a vector only for the
    /// payload and profile it was paid for.
    mod cache_reuse_tests {
        use super::*;
        use std::sync::{Arc, Mutex};

        const MODEL: &str = "reuse-profile";
        const VECTOR: [f32; 3] = [0.5, 0.25, 0.75];

        /// A store file holding one paid chunk, closed.
        fn paid_store(path: &std::path::Path) {
            let mut store = Store::open(path).unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"hash",
                    &[sample_chunk("Method")],
                    Some(&[VECTOR.to_vec()]),
                    None,
                    MODEL,
                    3,
                )
                .unwrap();
        }

        fn stamp_schema(path: &std::path::Path, version: i64) {
            Connection::open(path)
                .unwrap()
                .execute(
                    "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
                    params![version.to_string()],
                )
                .unwrap();
        }

        /// Run `f` and keep what it logged at warn or above, the levels a default run shows,
        /// each as `LEVEL message field=value ...`.
        fn visible_at_default_logging(f: impl FnOnce()) -> Vec<String> {
            use tracing_subscriber::prelude::*;

            struct Capture(Arc<Mutex<Vec<String>>>);
            impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
                fn on_event(
                    &self,
                    event: &tracing::Event<'_>,
                    _: tracing_subscriber::layer::Context<'_, S>,
                ) {
                    struct Line {
                        message: String,
                        fields: String,
                    }
                    impl tracing::field::Visit for Line {
                        fn record_debug(
                            &mut self,
                            field: &tracing::field::Field,
                            value: &dyn std::fmt::Debug,
                        ) {
                            if field.name() == "message" {
                                self.message = format!("{value:?}");
                            } else {
                                self.fields.push_str(&format!(" {}={value:?}", field.name()));
                            }
                        }
                    }
                    let level = *event.metadata().level();
                    if level > tracing::Level::WARN {
                        return;
                    }
                    let mut line = Line { message: String::new(), fields: String::new() };
                    event.record(&mut line);
                    self.0.lock().unwrap().push(format!("{level} {}{}", line.message, line.fields));
                }
            }

            let lines = Arc::new(Mutex::new(Vec::new()));
            crate::lifecycle::test_with_subscriber(
                tracing_subscriber::registry().with(Capture(lines.clone())),
                f,
            );
            // tracing-core briefly upgrades every registered dispatcher while another test thread
            // registers a callsite, so the subscriber may still be shared here; take the lines.
            let taken = std::mem::take(&mut *lines.lock().unwrap());
            taken
        }

        fn resets(lines: &[String]) -> Vec<&String> {
            lines.iter().filter(|line| line.contains("wiping derived cache")).collect()
        }

        #[test]
        fn a_schema_mismatch_reset_is_visible_by_default_with_the_found_and_expected_version() {
            for found in [SCHEMA_VERSION - 1, SCHEMA_VERSION + 1] {
                let dir = stdx::test_temp::tempdir().unwrap();
                let path = dir.path().join("search.db");
                paid_store(&path);
                stamp_schema(&path, found);

                let lines = visible_at_default_logging(|| {
                    let store = Store::open(&path).unwrap();
                    assert_eq!(store.file_count().unwrap(), 0, "the incompatible rows were kept");
                    assert_eq!(
                        Store::stored_schema_version(&store.conn).unwrap(),
                        Some(SCHEMA_VERSION)
                    );
                });

                let resets = resets(&lines);
                assert_eq!(resets.len(), 1, "expected one reset message in {lines:#?}");
                assert!(resets[0].starts_with("WARN "), "{}", resets[0]);
                assert!(
                    resets[0].ends_with(&format!(" from={found} to={SCHEMA_VERSION}")),
                    "{}",
                    resets[0]
                );
            }
        }

        #[test]
        fn a_compatible_reopen_keeps_rows_and_vectors_and_resets_nothing() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            paid_store(&path);

            for reopen in 0..2 {
                let lines = visible_at_default_logging(|| {
                    let store = Store::open(&path).unwrap();
                    assert_eq!(store.file_count().unwrap(), 1, "reopen {reopen} dropped the file");
                    assert_eq!(store.chunk_count().unwrap(), 1);
                    let vectors = store.load_all_embeddings(3).unwrap();
                    assert_eq!(vectors.len(), 1, "reopen {reopen} dropped the vector");
                    assert_eq!(vectors[0].1, VECTOR.to_vec());
                });
                assert!(resets(&lines).is_empty(), "a current store was reset: {lines:#?}");
            }
        }

        /// A store written when Windows keys carried the host separator is rebuilt, though its
        /// schema version is current: the rows are unreachable by any `/`-spelled lookup and
        /// still served, so nothing else would ever retire them. The log names this reason, not
        /// a schema change that did not happen.
        ///
        /// Windows only: the probe is inapplicable elsewhere, where a backslash is just a
        /// character in a file name (see `a_backslash_key_is_reset_at_most_once_on_any_host`).
        #[cfg(windows)]
        #[test]
        fn a_backslash_spelled_key_resets_the_store_on_the_next_open() {
            for (root_id, key_path) in
                [(r"cfe\one", "Module.bsl"), ("cfe/one", r"Common\Module.bsl")]
            {
                let dir = stdx::test_temp::tempdir().unwrap();
                let path = dir.path().join("search.db");
                paid_store(&path);
                Connection::open(&path)
                    .unwrap()
                    .execute("UPDATE files SET root_id = ?1, path = ?2", params![root_id, key_path])
                    .unwrap();

                let lines = visible_at_default_logging(|| {
                    let store = Store::open(&path).unwrap();
                    assert_eq!(store.file_count().unwrap(), 0, "{root_id:?} {key_path:?} was kept");
                    assert_eq!(store.file_hash(root_id, key_path).unwrap(), None);
                    assert_eq!(
                        Store::stored_schema_version(&store.conn).unwrap(),
                        Some(SCHEMA_VERSION)
                    );
                });
                let fired = resets(&lines);
                assert_eq!(fired.len(), 1, "expected one reset message in {lines:#?}");
                assert!(fired[0].contains("key_spelling"), "{}", fired[0]);
                assert!(!fired[0].contains("schema changed"), "{}", fired[0]);

                let again = visible_at_default_logging(|| {
                    Store::open(&path).unwrap();
                });
                assert!(resets(&again).is_empty(), "the rebuilt store reset again");
            }
        }

        /// Idempotence, the property a probe that fires on a surviving row would break: a store
        /// is reset by a backslash key at most once, and every open after the first leaves it
        /// alone. On Windows the first open resets (and the rebuilt store is clean); elsewhere
        /// the backslash is an ordinary file-name character and the row is never touched.
        #[test]
        fn a_backslash_key_is_reset_at_most_once_on_any_host() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            paid_store(&path);
            Connection::open(&path)
                .unwrap()
                .execute("UPDATE files SET root_id = ?1", params![r"cfe\one"])
                .unwrap();

            let first = visible_at_default_logging(|| {
                let store = Store::open(&path).unwrap();
                let kept = if cfg!(windows) { 0 } else { 1 };
                assert_eq!(store.file_count().unwrap(), kept);
            });
            assert_eq!(resets(&first).len(), usize::from(cfg!(windows)), "{first:#?}");

            for reopen in 0..3 {
                let again = visible_at_default_logging(|| {
                    Store::open(&path).unwrap();
                });
                assert!(resets(&again).is_empty(), "reopen {reopen} reset again: {again:#?}");
            }
        }

        /// The control: a current store whose keys are all `/`-spelled is left alone. Without it
        /// a probe that resets unconditionally would pass the test above.
        #[test]
        fn slash_spelled_keys_at_the_current_version_are_not_reset() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            {
                let mut store = Store::open(&path).unwrap();
                store
                    .reindex_file_with_identity(
                        "cfe/one",
                        "CommonModules/М/Ext/Module.bsl",
                        b"hash",
                        &[sample_chunk("Method")],
                        Some(&[VECTOR.to_vec()]),
                        None,
                        MODEL,
                        3,
                    )
                    .unwrap();
            }

            let lines = visible_at_default_logging(|| {
                let store = Store::open(&path).unwrap();
                assert_eq!(store.file_count().unwrap(), 1, "the file was dropped");
                assert_eq!(
                    store.file_hash("cfe/one", "CommonModules/М/Ext/Module.bsl").unwrap(),
                    Some(b"hash".to_vec()),
                    "the file hash did not survive"
                );
            });
            assert!(resets(&lines).is_empty(), "a /-spelled store was reset: {lines:#?}");
        }

        /// The preserving migration stamps the current schema inside its own transaction, so
        /// the structural check that follows finds nothing to wipe: the vectors written
        /// before root ids existed come through as bytes, and nothing reports a reset.
        #[test]
        fn a_root_migration_keeps_the_stored_vectors_and_reports_no_reset() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            write_pre_root_id_store(&path);

            let lines = visible_at_default_logging(|| {
                Store::open(&path).unwrap();
            });

            assert!(resets(&lines).is_empty(), "the migration was reported as a reset: {lines:#?}");
            let raw = Connection::open(&path).unwrap();
            let vectors: Vec<(i64, Vec<u8>)> = raw
                .prepare("SELECT id, embedding FROM chunks ORDER BY id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(vectors, vec![(21, vec![0xca, 0xfe]), (23, vec![0xbe, 0xef])]);
            assert_eq!(Store::stored_schema_version(&raw).unwrap(), Some(SCHEMA_VERSION));
        }

        /// A reset that dies after dropping its tables, before it commits, leaves the store as
        /// the earlier version wrote it: still stamped with that version and still holding its
        /// rows and vectors, so no later open takes an emptied store for a finished one.
        #[test]
        fn a_reset_that_fails_midway_leaves_the_previous_store_as_it_was() {
            let dir = stdx::test_temp::tempdir().unwrap();
            let path = dir.path().join("search.db");
            paid_store(&path);
            let found = SCHEMA_VERSION - 1;
            stamp_schema(&path, found);
            // The last step of a reset removes the vector sidecar beside the database; one that
            // is a directory cannot be removed, which fails the reset inside its transaction.
            let sidecar = dir.path().join("search.db.usearch.json");
            std::fs::create_dir(&sidecar).unwrap();
            std::fs::write(sidecar.join("held"), b"x").unwrap();

            assert!(Store::open(&path).is_err(), "the reset went through over a held sidecar");

            let raw = Connection::open(&path).unwrap();
            let stamped: String = raw
                .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(stamped, found.to_string(), "the failed reset changed the version");
            let rows: (i64, i64, i64) = raw
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM files), (SELECT COUNT(*) FROM chunks),
                            (SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .unwrap();
            assert_eq!(rows, (1, 1, 1), "the failed reset kept part of its wipe");
            drop(raw);

            std::fs::remove_dir_all(&sidecar).unwrap();
            let store = Store::open(&path).unwrap();
            assert_eq!(store.file_count().unwrap(), 0, "the retried reset did not finish");
            assert_eq!(Store::stored_schema_version(&store.conn).unwrap(), Some(SCHEMA_VERSION));
        }

        #[test]
        fn reuse_lookup_rejects_every_payload_drift_and_takes_the_exact_payload() {
            use crate::IndexedDocument;

            let chunk = sample_chunk("Method");
            let paid = IndexedDocument {
                collection: "code".to_owned(),
                root_id: CONFIGURATION_ROOT_ID.to_owned(),
                path: "Module.bsl".to_owned(),
                symbol_name: chunk.name.clone(),
                kind: "procedure".to_owned(),
                line_start: chunk.line_start,
                line_end: chunk.line_end,
                text: chunk.text.clone(),
                content_hash: "fixture".to_owned(),
                graph_context: None,
                source_span: None,
            };
            let mut store = Store::in_memory().unwrap();
            store
                .reindex_file_with_identity(
                    CONFIGURATION_ROOT_ID,
                    "Module.bsl",
                    b"old",
                    std::slice::from_ref(&chunk),
                    Some(&[VECTOR.to_vec()]),
                    None,
                    MODEL,
                    3,
                )
                .unwrap();
            let reusable = |document: &IndexedDocument| {
                store
                    .reusable_embeddings_for_documents(
                        CONFIGURATION_ROOT_ID,
                        "Module.bsl",
                        "code",
                        std::slice::from_ref(document),
                        MODEL,
                        3,
                        None,
                    )
                    .unwrap()[0]
                    .is_some()
            };

            assert!(reusable(&paid), "the payload it was paid for is reusable");
            type Drift = fn(&mut IndexedDocument);
            let drifts: [(&str, Drift); 4] = [
                ("text", |d| d.text.push_str("\n// edited")),
                ("graph_context", |d| d.graph_context = Some("Calls: Иная\n".to_owned())),
                ("kind", |d| d.kind = "function".to_owned()),
                ("symbol_name", |d| d.symbol_name.push('2')),
            ];
            for (field, drift) in drifts {
                let mut document = paid.clone();
                drift(&mut document);
                assert!(!reusable(&document), "a vector paid for another {field} was reused");
            }
        }
    }
}
