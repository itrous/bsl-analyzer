use super::*;

/// The tables whose row identity is the pair `(root_id, path)` rather than the
/// path alone, and the body each is created with.
///
/// One definition serves both the create path and the migration below, so the
/// shape a fresh store is born with and the shape an upgraded one is rebuilt
/// into cannot drift apart.
pub(super) struct RootKeyedTable {
    pub(super) name: &'static str,
    body: &'static str,
    suffix: &'static str,
}

pub(super) const ROOT_KEYED_TABLES: &[RootKeyedTable] = &[
    RootKeyedTable {
        name: "files",
        body: "
            id         INTEGER PRIMARY KEY,
            root_id    TEXT    NOT NULL DEFAULT '',
            path       TEXT    NOT NULL,
            hash       BLOB    NOT NULL,
            indexed_at INTEGER NOT NULL,
            collection TEXT    NOT NULL DEFAULT 'code',
            UNIQUE (root_id, path)
        ",
        suffix: "",
    },
    RootKeyedTable {
        name: "baseline_manifest_files",
        body: "
            root_id          TEXT    NOT NULL DEFAULT '',
            collection       TEXT    NOT NULL DEFAULT 'code',
            path             TEXT    NOT NULL,
            file_fingerprint TEXT    NOT NULL,
            PRIMARY KEY (collection, root_id, path)
        ",
        suffix: "",
    },
    RootKeyedTable {
        name: "overlay_files",
        body: "
            id         INTEGER PRIMARY KEY,
            root_id    TEXT    NOT NULL DEFAULT '',
            path       TEXT    NOT NULL,
            hash       BLOB    NOT NULL,
            indexed_at INTEGER NOT NULL,
            collection TEXT    NOT NULL DEFAULT 'code',
            UNIQUE (root_id, path)
        ",
        suffix: "",
    },
    RootKeyedTable {
        name: "overlay_fingerprint_cache",
        body: "
            root_id              TEXT    NOT NULL DEFAULT '',
            path                 TEXT    NOT NULL,
            collection           TEXT    NOT NULL DEFAULT 'code',
            file_size            INTEGER NOT NULL,
            file_mtime_secs      INTEGER NOT NULL,
            file_mtime_nanos     INTEGER NOT NULL,
            content_fingerprint  TEXT    NOT NULL,
            manifest_snapshot_id TEXT    NOT NULL,
            canonical            TEXT    NOT NULL DEFAULT '',
            PRIMARY KEY (root_id, path)
        ",
        suffix: "",
    },
    RootKeyedTable {
        name: "context_dirty",
        body: "
            root_id    TEXT    NOT NULL DEFAULT '',
            path       TEXT    NOT NULL,
            collection TEXT    NOT NULL DEFAULT 'code',
            marked_at  INTEGER NOT NULL,
            seq        INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (root_id, path, collection)
        ",
        suffix: " WITHOUT ROWID",
    },
];

impl RootKeyedTable {
    fn create_as(&self, name: &str) -> String {
        format!("CREATE TABLE IF NOT EXISTS {name} ({}){};", self.body, self.suffix)
    }
}

impl Store {
    /// Give the path-keyed tables their `root_id` column without losing a row.
    ///
    /// The identity of a row moved from `path` to `(root_id, path)`, and SQLite
    /// cannot alter a `UNIQUE`/`PRIMARY KEY` clause in place: each table has to
    /// be rebuilt. The ordinary route for a shape change — bump the version and
    /// let the store be wiped — is exactly what must not happen here, because a
    /// wipe costs a full re-index and re-embedding of a corpus that has not
    /// changed at all. Every existing row is the configuration's, which is what
    /// the reserved empty id means, so the default value alone carries them over.
    ///
    /// The entry condition is the shape of the table, not the recorded version:
    /// a store written before versioning existed reports no version at all and
    /// would sail past a version check into the new code with its old
    /// constraints intact.
    ///
    /// One consequence is deliberate. A daemon of the previous release keeps a
    /// connection to this file open while it drains, and the lease does not gate
    /// the lexical side of the index, so its upserts start failing against the
    /// new constraint the moment this runs. That process keeps serving the index
    /// it already holds and exits with its last session; the store itself stays
    /// consistent and belongs to the newer daemon. Splitting the file per schema
    /// would remove the window at the price of copying the whole store on every
    /// upgrade.
    pub(super) fn migrate_root_keyed_tables_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        let pending: Vec<&RootKeyedTable> = ROOT_KEYED_TABLES
            .iter()
            .filter(|table| Self::table_awaits_root_id(&self.conn, table.name))
            .collect();
        if pending.is_empty() {
            return Ok(ControlFlow::Continue(()));
        }

        // Dropping `files` with foreign keys enforced would cascade its chunks
        // away — the embeddings this migration exists to preserve. The pragma is
        // a no-op inside a transaction, so the window is opened here and closed
        // whatever happens, including on a failed rebuild.
        self.conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        let rebuilt = self.rebuild_root_keyed_tables(&pending, checkpoint);
        let restored = self.conn.execute_batch("PRAGMA foreign_keys = ON;");
        let rebuilt = rebuilt?;
        restored?;
        Ok(rebuilt)
    }

    /// Whether the table exists and still lacks `root_id`. A missing table is
    /// not pending: it will be created in the current shape.
    pub(super) fn table_awaits_root_id(conn: &Connection, table: &str) -> bool {
        let columns = Self::column_names(conn, table);
        !columns.is_empty() && !columns.iter().any(|column| column == "root_id")
    }

    pub(super) fn column_names(conn: &Connection, table: &str) -> Vec<String> {
        let Ok(mut stmt) = conn.prepare("SELECT name FROM pragma_table_info(?1)") else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![table], |row| row.get::<_, String>(0)) else {
            return Vec::new();
        };
        rows.filter_map(Result::ok).collect()
    }

    pub(super) fn rebuild_root_keyed_tables(
        &self,
        pending: &[&RootKeyedTable],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        let mut observation = Mutation::new(&self.path, Reason::RootTransition);
        observation.record.kind = "root_key_migration";
        observation.record.emit(crate::lifecycle::Context::current().is_some());
        let counts = Counts::default();
        let tx = self.conn.unchecked_transaction()?;
        for table in pending {
            let staging = format!("{}_root_id_migration", table.name);
            tx.execute_batch(&table.create_as(&staging))?;
            // The columns to carry over are read off both tables rather than
            // written out here: a store old enough to predate one of the
            // additive column adds would otherwise fail on a column that its
            // copy of the table never had.
            let carried: Vec<String> = Self::column_names(&tx, table.name)
                .into_iter()
                .filter(|column| Self::column_names(&tx, &staging).contains(column))
                .collect();
            let carried = carried.join(", ");
            let mut offset = 0usize;
            loop {
                let copied = tx.execute(
                    &format!(
                        "INSERT INTO {staging} ({carried}) SELECT {carried} FROM {} LIMIT ?1 OFFSET ?2",
                        table.name
                    ),
                    params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64, offset as i64],
                )?;
                offset += copied;
                if copied == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                    if tx.rollback().is_ok() {
                        observation.finish(Outcome::Cancelled, Counts::default());
                    }
                    return Ok(ControlFlow::Break(()));
                }
                if copied < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                    break;
                }
            }
            tx.execute_batch(&format!(
                "DROP TABLE {};
                 ALTER TABLE {staging} RENAME TO {};",
                table.name, table.name
            ))?;
        }

        // The rebuild leaves `chunks` pointing at a table that was dropped and
        // recreated under the same name; this is where a mistake in that dance
        // shows up, while the transaction can still be rolled back.
        let violations: i64 =
            tx.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |row| row.get(0))?;
        if violations != 0 {
            return Err(SearchError::Index(format!(
                "root_id migration left {violations} dangling foreign key reference(s)"
            )));
        }

        // Stamped forward here, inside the same transaction, so the structural
        // migration that runs next sees a current store and leaves it alone
        // instead of wiping the rows just carried over. A store with no `meta`
        // table at all is stamped by that migration instead.
        if !Self::column_names(&tx, "meta").is_empty() {
            observation.record.version_kind = Some("schema");
            observation.record.to_version = Some(SCHEMA_VERSION);
            tx.execute(
                "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
                params![SCHEMA_VERSION.to_string()],
            )?;
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(ControlFlow::Continue(()))
    }

    /// Whether any root-keyed table holds a key spelled with a backslash.
    ///
    /// Keys are `/`-spelled on every platform; a store written before that held the host
    /// separator on Windows, and those rows are unreachable by any lookup yet still served,
    /// so the cache cannot be reconciled and is rebuilt. The table shape did not change, hence
    /// no `SCHEMA_VERSION` bump (which would also re-index Linux needlessly).
    ///
    /// Asked on Windows only, and that is not a half-measure. The stale spelling arose only
    /// there: on any other host a pre-fix key was already `/`-spelled, so there is nothing to
    /// migrate, and a backslash in a Unix file name is an ordinary character that must be left
    /// alone (probing there would wipe such a store at every open, for ever). On Windows a
    /// backslash cannot occur inside a file name, so after the reset the rebuilt rows are
    /// `/`-spelled and the probe never fires again: idempotent where it applies, inapplicable
    /// elsewhere. One `LIMIT 1` per table and no counting, since this runs at every open.
    pub(super) fn holds_host_separator_key(conn: &Connection) -> Result<bool, SearchError> {
        if !cfg!(windows) {
            return Ok(false);
        }
        for table in ROOT_KEYED_TABLES {
            let columns = Self::column_names(conn, table.name);
            let tests: Vec<String> = ["root_id", "path"]
                .into_iter()
                .filter(|key| columns.iter().any(|column| column == key))
                .map(|key| format!("instr({key}, char(92)) > 0"))
                .collect();
            if tests.is_empty() {
                continue;
            }
            let sql =
                format!("SELECT 1 FROM \"{}\" WHERE {} LIMIT 1", table.name, tests.join(" OR "));
            if conn.query_row(&sql, [], |_| Ok(())).optional()?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Reconcile the structural schema in a single transaction: wipe a stale cache,
    /// (re)create the current tables, and stamp the version atomically. Under WAL a
    /// crash mid-reconcile rolls back to the prior consistent state, so the next open
    /// never sees a half-wiped database it would mistake for a pre-versioning one (whose
    /// data must be kept). Distinct from [`Self::migrate_embed_text_version`], a soft
    /// re-embed that leaves the schema intact.
    pub(super) fn migrate_structural_schema(&self) -> Result<(), SearchError> {
        // Two processes may bootstrap the same derived cache. Taking the writer reservation
        // before reading the version prevents both from observing the same pre-migration state
        // and then racing a deferred read transaction's upgrade to writer.
        let mut observation = Mutation::new(&self.path, Reason::Startup);
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let stored = Self::stored_schema_version(&tx)?;
        observation.record.version_kind = Some("schema");
        observation.record.from_version = stored;
        observation.record.to_version = Some(SCHEMA_VERSION);
        if let Some(stored) = stored {
            let schema_changed = stored != SCHEMA_VERSION;
            // Only asked when the version matches: a mismatch wipes anyway, and the log line
            // must name the reason that actually fired.
            let spelled_with_host_separator =
                !schema_changed && Self::holds_host_separator_key(&tx)?;
            if schema_changed || spelled_with_host_separator {
                observation.record.reason =
                    if schema_changed { Reason::SchemaReset } else { Reason::KeySpelling };
                observation.record.emit(crate::lifecycle::Context::current().is_some());
                if schema_changed {
                    tracing::warn!(
                        from = stored,
                        to = SCHEMA_VERSION,
                        "search index schema changed; wiping derived cache to rebuild"
                    );
                } else {
                    tracing::warn!(
                        reason = "key_spelling",
                        "search index keys are spelled with a host separator; wiping derived cache to rebuild"
                    );
                }
                for (table, target) in [
                    ("chunks", &mut counts.sqlite_vectors_removed),
                    ("overlay_chunks", &mut counts.overlay_vectors_removed),
                    ("overlay_embedding_cache", &mut counts.overlay_cache_entries_removed),
                ] {
                    let columns = Self::column_names(&tx, table);
                    if columns.is_empty() {
                        let exists = tx.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |row| row.get::<_, i64>(0)).ok().and_then(|n| u64::try_from(n).ok());
                        *target = if exists == Some(0) { Some(0) } else { None };
                    } else {
                        let predicate = if table == "overlay_embedding_cache" {
                            ""
                        } else {
                            " WHERE embedding IS NOT NULL"
                        };
                        observe_count(
                            &tx,
                            &format!("SELECT COUNT(*) FROM {table}{predicate}"),
                            [],
                            target,
                        );
                    }
                }
                Self::wipe_all_tables(&tx)?;
            }
        }
        if Self::column_names(&tx, "overlay_embedding_cache")
            .iter()
            .any(|column| column == "content_hash")
        {
            observation.record.reason = Reason::SchemaReset;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM overlay_embedding_cache",
                [],
                &mut counts.overlay_cache_entries_removed,
            );
        }
        Self::create_schema(&tx)?;
        // Additive columns are added in place, NOT via a SCHEMA_VERSION bump: a version
        // mismatch wipes every derived table, which is exactly what an additive change
        // exists to avoid. `create_schema` only creates missing tables, so an existing
        // database needs the column grafted onto its live table, data intact.
        Self::ensure_column(
            &tx,
            "overlay_fingerprint_cache",
            "canonical",
            "TEXT NOT NULL DEFAULT ''",
        )?;

        Self::ensure_embedding_generation(&tx, &self.path)?;
        tx.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(())
    }

    /// Add `column` to `table` when it is missing — the in-place half of an additive schema
    /// change. A no-op on a fresh database, whose `CREATE TABLE` already carries the column.
    pub(super) fn ensure_column(
        tx: &Connection,
        table: &str,
        column: &str,
        definition: &str,
    ) -> Result<(), SearchError> {
        let mut stmt = tx.prepare(&format!("PRAGMA table_info({table})"))?;
        let exists = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(|name| name.ok())
            .any(|name| name == column);
        if !exists {
            tx.execute(&format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"), [])?;
        }
        Ok(())
    }

    /// Guarantee the `embedding_generation` counter exists, and invalidate stale vector artifacts
    /// whenever it has to be (re)created. The counter is absent in exactly three cases — a fresh
    /// database, one just wiped by [`Self::wipe_all_tables`] above, or a corrupt one that lost the
    /// row — and in all of them a persisted index/sidecar cannot be trusted against the
    /// freshly-reset counter (the wipe drops the row via `DROP TABLE`, firing no trigger, so a
    /// surviving generation-0 sidecar would otherwise false-accept). So when the row is missing we
    /// remove the artifacts FIRST, fallibly: a sidecar that cannot be deleted aborts the migration
    /// before `tx.commit()` (the transaction rolls back) rather than leave an emptied/reset database
    /// next to a loadable sidecar. Seeding only after a successful removal keeps the counter and the
    /// on-disk artifacts consistent. A normal open (row present) skips all of this.
    pub(super) fn ensure_embedding_generation(
        tx: &Connection,
        db_path: &Path,
    ) -> Result<(), SearchError> {
        if Self::read_embedding_generation(tx)? != Self::MISSING_GENERATION {
            return Ok(());
        }
        // SQLite reports an empty filename for memory/temporary databases: they
        // have no persisted vector artifacts, even if the Store has a display path.
        if tx.path() != Some("") {
            crate::vector_persist::remove_artifacts(db_path)?;
        }
        tx.execute("INSERT INTO meta (key, value) VALUES ('embedding_generation', '0')", [])?;
        Ok(())
    }

    /// The structural schema version recorded in `meta`, or `None` for a fresh or
    /// pre-versioning database (no `meta` table, or no `schema_version` row).
    pub(super) fn stored_schema_version(conn: &Connection) -> Result<Option<i64>, SearchError> {
        let has_meta = conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                [],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !has_meta {
            return Ok(None);
        }
        let version = conn
            .query_row("SELECT value FROM meta WHERE key = 'schema_version'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .and_then(|v| v.parse().ok());
        Ok(version)
    }

    /// Drop every table so [`Self::create_schema`] can recreate the current structure.
    /// FTS5 virtual tables are dropped first so their shadow tables vanish before the
    /// generic enumeration runs (dropping a shadow table directly is an error). The
    /// `embedding_generation` triggers are dropped before any table: dropping the parent
    /// `files` table runs its FK `ON DELETE CASCADE` onto `chunks` (foreign keys are ON and
    /// the pragma cannot be toggled inside this transaction), which would otherwise fire
    /// `chunks_gen_del` against an already-dropped `meta` table and abort the wipe.
    pub(super) fn wipe_all_tables(conn: &Connection) -> Result<(), SearchError> {
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS chunks_gen_ins;
             DROP TRIGGER IF EXISTS chunks_gen_upd;
             DROP TRIGGER IF EXISTS chunks_gen_del;
             DROP TRIGGER IF EXISTS files_gen_del;
             DROP TABLE IF EXISTS chunks_fts; DROP TABLE IF EXISTS overlay_chunks_fts;",
        )?;
        for table in ["files", "baseline_manifest", "baseline_manifest_files"] {
            for suffix in ["ins", "upd", "del"] {
                conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {table}_baseline_{suffix};"))?;
            }
        }
        let names: Vec<String> = {
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<_, _>>()?
        };
        for name in names {
            conn.execute(&format!("DROP TABLE IF EXISTS \"{name}\""), [])?;
        }
        Ok(())
    }

    /// Force a full re-embed when the embedding-text format has changed since this
    /// database was built (see [`EMBED_TEXT_VERSION`]). A fresh database just records
    /// the current version.
    pub(super) fn migrate_embed_text_version_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        let version: i64 = self.conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != EMBED_TEXT_VERSION {
            let mut observation = Mutation::new(&self.path, Reason::EmbedTextVersion);
            observation.record.version_kind = Some("embed_text");
            observation.record.from_version = Some(version);
            observation.record.to_version = Some(EMBED_TEXT_VERSION);
            observation.record.emit(crate::lifecycle::Context::current().is_some());
            let tx = self.conn.unchecked_transaction()?;
            let mut cleared = 0usize;
            loop {
                let batch = tx.execute(
                    "UPDATE files SET hash = zeroblob(0)
                     WHERE id IN (SELECT id FROM files WHERE length(hash) > 0 LIMIT ?1)",
                    params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64],
                )?;
                cleared += batch;
                if batch == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                    if tx.rollback().is_ok() {
                        observation.finish(Outcome::Cancelled, Counts::default());
                    }
                    return Ok(ControlFlow::Break(()));
                }
                if batch < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                    break;
                }
            }
            tx.pragma_update(None, "user_version", EMBED_TEXT_VERSION)?;
            if checkpoint().is_break() {
                if tx.rollback().is_ok() {
                    observation.finish(Outcome::Cancelled, Counts::default());
                }
                return Ok(ControlFlow::Break(()));
            }
            tx.commit()?;
            observation.finish(
                Outcome::Committed,
                Counts { hashes_cleared: cleared as u64, ..Counts::default() },
            );
            if cleared > 0 {
                tracing::info!(
                    cleared,
                    from = version,
                    to = EMBED_TEXT_VERSION,
                    "embed-text format changed; cleared file hashes to force re-embed"
                );
            }
        }
        Ok(ControlFlow::Continue(()))
    }

    pub(super) fn create_schema(conn: &Connection) -> Result<(), SearchError> {
        // Created first, and from the shared definitions: `chunks` and
        // `overlay_chunks` reference them, and their shape must be the one the
        // migration rebuilds into.
        for table in ROOT_KEYED_TABLES {
            conn.execute_batch(&table.create_as(table.name))?;
        }

        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS meta (
                key   TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chunks (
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

            CREATE INDEX IF NOT EXISTS idx_chunks_file
                ON chunks(file_id);

            CREATE TABLE IF NOT EXISTS chunk_source_spans (
                chunk_id          INTEGER PRIMARY KEY REFERENCES chunks(id) ON DELETE CASCADE,
                byte_start        INTEGER NOT NULL,
                byte_end          INTEGER NOT NULL,
                parent_byte_start INTEGER NOT NULL,
                parent_byte_end   INTEGER NOT NULL,
                part_index        INTEGER NOT NULL,
                part_count        INTEGER NOT NULL,
                parent_symbol     TEXT NOT NULL
            );

            CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
                symbol_name,
                text,
                tokenize='unicode61'
            );
            ",
        )?;

        let _ = conn
            .execute("ALTER TABLE files ADD COLUMN collection TEXT NOT NULL DEFAULT 'code'", []);
        // Idempotent column add for databases created before graph-enriched embeddings;
        // the error when it already exists is intentionally ignored.
        let _ = conn.execute("ALTER TABLE chunks ADD COLUMN graph_context TEXT", []);

        conn.execute_batch(
            "
            -- Baseline manifest metadata for workspace code.
            -- Stores the selected snapshot identity and manifest snapshot.
            CREATE TABLE IF NOT EXISTS baseline_manifest (
                id              INTEGER PRIMARY KEY CHECK (id = 1),
                snapshot_id     TEXT    NOT NULL,
                fingerprint     TEXT,
                manifest_files  INTEGER NOT NULL DEFAULT 0,
                fetched_at      TEXT    NOT NULL
            );

            -- Overlay files: files that are locally modified or new relative to
            -- the baseline manifest. These are separate from the main `files`
            -- table so baseline rows never appear in local storage.
            -- Overlay chunks: lexical chunks belonging to overlay files.
            CREATE TABLE IF NOT EXISTS overlay_chunks (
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

            CREATE INDEX IF NOT EXISTS idx_overlay_chunks_file
                ON overlay_chunks(file_id);

            CREATE TABLE IF NOT EXISTS overlay_chunk_source_spans (
                chunk_id          INTEGER PRIMARY KEY REFERENCES overlay_chunks(id) ON DELETE CASCADE,
                byte_start        INTEGER NOT NULL,
                byte_end          INTEGER NOT NULL,
                parent_byte_start INTEGER NOT NULL,
                parent_byte_end   INTEGER NOT NULL,
                part_index        INTEGER NOT NULL,
                part_count        INTEGER NOT NULL,
                parent_symbol     TEXT NOT NULL
            );

            -- FTS index for overlay chunks.
            CREATE VIRTUAL TABLE IF NOT EXISTS overlay_chunks_fts USING fts5(
                symbol_name,
                text,
                tokenize='unicode61'
            );

            -- Persisted overlay fingerprint cache: avoids re-reading and
            -- re-hashing unchanged files on MCP server restart.
            -- Persisted overlay embedding cache: avoids re-embedding
            -- unchanged overlay chunks on MCP server restart. Keyed by the
            -- embedding key (hash of the embedded text), not raw chunk text.
            CREATE TABLE IF NOT EXISTS overlay_embedding_cache (
                embedding_key TEXT NOT NULL PRIMARY KEY,
                model_id      TEXT NOT NULL,
                dimension     INTEGER NOT NULL,
                embedding     BLOB NOT NULL
            );

            -- Context-dirty registry: workspace files whose stored graph_context (and
            -- hence embedding) is stale because a metadata `.xml` they own or read
            -- changed. Kept as a side table, NOT a `chunks` column, so marking never
            -- fires the embedding-generation triggers and invalidates the vector
            -- sidecar. A later reindex/embed pass re-renders the context and clears the
            -- entry; a lost row (a schema wipe) is harmless — the next drift re-marks it.
            -- `seq` is a monotonic mark stamp drawn from the `mark_seq` row of `meta` (see
            -- `Store::next_mark_seq`), so every process writing this file shares one
            -- sequence: a graph build's
            -- post-publish refresh consumes only rows at or below the build's captured
            -- start-seq, so a drift that lands after the build started is never cleared
            -- against the pre-drift graph. Re-marking a row bumps its `seq`, so a clear
            -- bounded by an older start-seq skips a row a fresher drift just re-stamped.
            ",
        )?;

        // Every spelling a walk reached an indexed file through, with the key it was stored
        // under. Attribution cannot be redone once the links are gone — a removal arrives as
        // the path the watcher saw, and ranking the roots then may name a different file —
        // so the pair is recorded where it is born and looked up here (github#192). The
        // spelling is the primary key: a record lives exactly as long as that spelling means
        // that key, so re-attributing a spelling (a link replaced by a regular file)
        // overwrites it, while the old key keeps its own record under its own spelling.
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS path_spellings (
                spelling   TEXT PRIMARY KEY,
                root_id    TEXT NOT NULL,
                path       TEXT NOT NULL,
                collection TEXT NOT NULL DEFAULT 'code'
            );
            ",
        )?;

        Self::migrate_overlay_embedding_cache_key(conn)?;
        Self::migrate_overlay_tombstones_removal(conn)?;

        Self::create_embedding_generation_triggers(conn)?;
        Self::create_baseline_version_triggers(conn)?;

        Ok(())
    }

    /// The `baseline_version` counter a point refresh compares against: moved by triggers on
    /// every write to `files`, `baseline_manifest` and `baseline_manifest_files`, so a write
    /// through ANY connection — the embedding pass's own, a manifest replacement in its own
    /// transaction — moves it. The row is seeded with a random value, so a wipe that drops
    /// and reseeds it does not come back to a value a prepared refresh still holds.
    pub(super) fn create_baseline_version_triggers(conn: &Connection) -> Result<(), SearchError> {
        conn.execute(
            "INSERT OR IGNORE INTO meta (key, value) VALUES ('baseline_version', abs(random()))",
            [],
        )?;
        let bump = "UPDATE meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT) \
                    WHERE key = 'baseline_version';";
        for table in ["files", "baseline_manifest", "baseline_manifest_files"] {
            for (suffix, event) in [("ins", "INSERT"), ("upd", "UPDATE"), ("del", "DELETE")] {
                conn.execute_batch(&format!(
                    "CREATE TRIGGER IF NOT EXISTS {table}_baseline_{suffix} AFTER {event} \
                     ON {table} BEGIN {bump} END;"
                ))?;
            }
        }
        Ok(())
    }

    /// Drop and recreate `overlay_embedding_cache` when it still has the legacy `content_hash`
    /// column. The cache used to be keyed by the hash of the raw chunk text; it is now keyed by the
    /// embedding key (the hash of the actual embedded text, which folds in module / symbol / kind /
    /// graph context). The two keys never collide, so old rows could never be reused under the new
    /// keying anyway. Dropping them is safe: the cache is rebuilt on miss by re-embedding, so this
    /// only costs the next warmup a re-embed of the affected chunks.
    pub(super) fn migrate_overlay_embedding_cache_key(
        conn: &Connection,
    ) -> Result<(), SearchError> {
        let has_legacy_column = conn
            .prepare("PRAGMA table_info(overlay_embedding_cache)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|column| column == "content_hash");

        if has_legacy_column {
            conn.execute_batch(
                "
                DROP TABLE overlay_embedding_cache;
                CREATE TABLE overlay_embedding_cache (
                    embedding_key TEXT NOT NULL PRIMARY KEY,
                    model_id      TEXT NOT NULL,
                    dimension     INTEGER NOT NULL,
                    embedding     BLOB NOT NULL
                );
                ",
            )?;
        }

        Ok(())
    }

    /// Drop `overlay_tombstones`, the negative carrier a removal used to keep.
    ///
    /// Nothing in production ever read it: the promise it was introduced for — a baseline
    /// hit must not resurrect a file deleted locally — is delivered by the overlay's own
    /// hidings ([`crate::workspace_overlay::WorkspaceOverlayCache::remove_known_deleted`]),
    /// which live in memory and are rebuilt by the full warmup. The store row, the dirty
    /// mark and the fingerprint retraction each still carry their own truth; this table
    /// carried none, so an upgraded store stops paying a write per removal (github#233).
    pub(super) fn migrate_overlay_tombstones_removal(conn: &Connection) -> Result<(), SearchError> {
        conn.execute_batch("DROP TABLE IF EXISTS overlay_tombstones;")?;
        Ok(())
    }

    /// A monotonic counter bumped by triggers on every write that can change the set of
    /// `(chunks.id, chunks.embedding)` rows the vector index is built from. The persisted index's
    /// sidecar records the generation it was built at, so [`crate::vector_persist::try_load`] can
    /// confirm "nothing changed since" with a single-row read instead of scanning every embedding
    /// BLOB (see `embedding_generation` / `load_all_embeddings_with_generation`).
    ///
    /// Coverage (auditable contract): `insert_chunk` and all `reindex_*` inserts fire
    /// `chunks_gen_ins`; the reindex delete-phases and `delete_chunks_for_file` fire `chunks_gen_del`;
    /// `set_chunk_embedding` fires `chunks_gen_upd`; `remove_file` / `clear_collection` delete `files`
    /// rows (and cascade to `chunks`) and fire `files_gen_del`. The `files_gen_del` trigger makes the
    /// counter advance on a file removal regardless of the `recursive_triggers` pragma, so we never
    /// depend on whether an FK cascade fires the `chunks` delete trigger. `upsert_file`,
    /// `clear_file_hashes`, and `migrate_embed_text_version` touch only `files` metadata, not the
    /// indexed embedding set, and intentionally do not bump. Over-bumping is safe (only forces a
    /// rebuild); under-bumping would serve a stale index, so the triggers err toward bumping. A
    /// destructive `wipe_all_tables` resets the counter (DROP TABLE fires no trigger); the counter
    /// row itself is (re)seeded by [`Self::ensure_embedding_generation`], which deletes any stale
    /// persisted artifacts whenever it has to recreate the row so the reset can never match a
    /// pre-wipe sidecar. These triggers reference the `meta` row but do not create it.
    pub(super) fn create_embedding_generation_triggers(
        conn: &Connection,
    ) -> Result<(), SearchError> {
        conn.execute_batch(
            "
            CREATE TRIGGER IF NOT EXISTS chunks_gen_ins AFTER INSERT ON chunks BEGIN
                UPDATE meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                WHERE key = 'embedding_generation';
            END;
            CREATE TRIGGER IF NOT EXISTS chunks_gen_upd AFTER UPDATE OF embedding ON chunks BEGIN
                UPDATE meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                WHERE key = 'embedding_generation';
            END;
            CREATE TRIGGER IF NOT EXISTS chunks_gen_del AFTER DELETE ON chunks BEGIN
                UPDATE meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                WHERE key = 'embedding_generation';
            END;
            CREATE TRIGGER IF NOT EXISTS files_gen_del AFTER DELETE ON files BEGIN
                UPDATE meta SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
                WHERE key = 'embedding_generation';
            END;
            ",
        )?;
        Ok(())
    }
}
