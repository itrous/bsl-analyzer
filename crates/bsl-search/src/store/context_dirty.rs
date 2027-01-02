use super::*;

impl Store {
    pub fn file_hash(&self, root_id: &str, path: &str) -> Result<Option<Vec<u8>>, SearchError> {
        let hash = self
            .conn
            .query_row(
                "SELECT hash FROM files WHERE root_id = ?1 AND path = ?2",
                params![root_id, path],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        Ok(hash)
    }

    pub fn upsert_file(
        &self,
        root_id: &str,
        path: &str,
        hash: &[u8],
        collection: &str,
    ) -> Result<i64, SearchError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        self.conn.execute(
            "INSERT INTO files (root_id, path, hash, indexed_at, collection)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, path) DO UPDATE SET hash = ?3, indexed_at = ?4, collection = ?5",
            params![root_id, path, hash, now, collection],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Remove one file (its `files` row, cascaded `chunks`, and the matching FTS rows)
    /// from `collection`, atomically. The FTS delete and the `files` delete run in one
    /// transaction so a failure between them cannot leave an orphaned FTS row or a
    /// `files` row without its FTS. The delete is scoped to `collection` so a same-named
    /// path in another collection is never touched, and to `root_id` so the same
    /// relative path under another source root — which a `cfe` extension repeats
    /// wholesale — keeps its own row.
    pub fn remove_file(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
    ) -> Result<(), SearchError> {
        self.remove_file_with_token_layout(root_id, path, collection, None)
    }

    pub(crate) fn remove_file_with_token_layout(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
        token_layout_claim: Option<&str>,
    ) -> Result<(), SearchError> {
        let mut observation = Mutation::new(&self.path, Reason::FileDeleted);
        observation.record.files = 1;
        observation.record.examples.push(format!(
            "{}:{}:{}",
            crate::lifecycle::bounded(collection, 48),
            crate::lifecycle::bounded(root_id, 64),
            crate::lifecycle::bounded(path, 128)
        ));
        let mut counts = Counts::default();
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        Self::match_token_layout_claim(&tx, token_layout_claim)?;
        tx.execute(
            "DELETE FROM chunks_fts WHERE rowid IN (
                 SELECT c.id FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 WHERE f.root_id = ?1 AND f.path = ?2 AND f.collection = ?3
             )",
            params![root_id, path, collection],
        )?;
        observe_count(
            &tx,
            "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE root_id = ?1 AND path = ?2 AND collection = ?3)",
            params![root_id, path, collection],
            &mut counts.sqlite_vectors_removed,
        );
        tx.execute(
            "DELETE FROM files WHERE root_id = ?1 AND path = ?2 AND collection = ?3",
            params![root_id, path, collection],
        )?;
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(())
    }

    /// The row ids of every chunk owned by `path` in `collection`. Collected before a
    /// [`Self::remove_file`] so the caller can evict exactly those vectors from the live
    /// index incrementally, instead of rebuilding it from scratch.
    pub fn chunk_ids_for_file(
        &self,
        collection: &str,
        root_id: &str,
        path: &str,
    ) -> Result<Vec<i64>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT c.id FROM chunks c
             JOIN files f ON f.id = c.file_id
             WHERE f.root_id = ?1 AND f.path = ?2 AND f.collection = ?3",
        )?;
        let ids = stmt
            .query_map(params![root_id, path, collection], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    pub fn delete_chunks_for_file(&self, file_id: i64) -> Result<(), SearchError> {
        let observation = Mutation::new(&self.path, Reason::ExplicitRebuild);
        self.conn.execute("DELETE FROM chunks WHERE file_id = ?1", params![file_id])?;
        observation.finish(
            Outcome::Committed,
            Counts { sqlite_vectors_removed: None, ..Counts::default() },
        );
        Ok(())
    }

    /// A handle to the observed mark-seq high-water (see [`Self::mark_seq`]). The graph
    /// layer captures its value at build start to bound the marks its publish may consume.
    pub fn mark_seq_handle(&self) -> Arc<AtomicI64> {
        Arc::clone(&self.mark_seq)
    }

    /// Reserve the next mark sequence from the persisted counter, on `conn` (the caller's
    /// transaction, so the stamp and the row it lands on commit together).
    ///
    /// The counter lives in the database rather than in this process, so the sequence stays
    /// strictly increasing across every store that ever opens the file — including two
    /// daemon generations overlapping on one workspace. SQLite serializes the bumping write
    /// against every other connection, so two allocations can neither collide nor rewind;
    /// clearing rows never touches the counter, so a value a build captured earlier stays
    /// below every mark stamped afterward.
    pub(super) fn next_mark_seq(conn: &Connection) -> Result<i64, SearchError> {
        let seq = conn.query_row(
            "INSERT INTO meta (key, value) VALUES ('mark_seq', '1')
             ON CONFLICT(key) DO UPDATE SET value = CAST(CAST(value AS INTEGER) + 1 AS TEXT)
             RETURNING CAST(value AS INTEGER)",
            [],
            |row| row.get(0),
        )?;
        Ok(seq)
    }

    /// Raise the persisted counter above every surviving mark, and mirror it into the
    /// in-memory high-water.
    ///
    /// The counter row is absent on a pre-counter database and dropped by a schema wipe,
    /// while `context_dirty` rows can survive both; seeding from the larger of the two keeps
    /// the next allocation above every stamp still on disk instead of re-issuing seqs a
    /// surviving row already holds.
    pub(super) fn seed_mark_seq(&self) -> Result<(), SearchError> {
        let (rows_max, context_pending): (i64, bool) = self.conn.query_row(
            "SELECT COALESCE(MAX(seq), 0), EXISTS(SELECT 1 FROM context_dirty WHERE collection = 'code') FROM context_dirty",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        self.startup_context_pending.store(context_pending, Ordering::Relaxed);
        let seeded: i64 = self.conn.query_row(
            "INSERT INTO meta (key, value) VALUES ('mark_seq', ?1)
             ON CONFLICT(key) DO UPDATE SET value = CAST(MAX(CAST(value AS INTEGER), ?1) AS TEXT)
             RETURNING CAST(value AS INTEGER)",
            params![rows_max],
            |row| row.get(0),
        )?;
        self.observe_mark_seq(seeded);
        Ok(())
    }

    pub(crate) fn startup_context_pending(&self) -> bool {
        self.startup_context_pending.load(Ordering::Relaxed)
    }

    /// Raise the local high-water to `seq` (never lower it): concurrent marks through this
    /// same store may commit out of order, and another process's allocations are invisible
    /// here until one of ours returns a seq above them.
    pub(super) fn observe_mark_seq(&self, seq: i64) {
        self.mark_seq.fetch_max(seq, Ordering::SeqCst);
    }

    pub(crate) fn observe_committed_mark_seq(&self, seq: i64) {
        self.observe_mark_seq(seq);
    }

    /// The highest mark seq the database at `path` has issued to ANYONE.
    ///
    /// A store's own high-water only tracks the stamps it allocated, so it sits below anything
    /// another process wrote. That is safe for a bound but not sufficient: a mark stamped by a
    /// second daemon would stay below every bound this one ever captures, and a mark no bound
    /// covers is a mark no publish ever consumes — the file's context would stay stale for
    /// good. A build captures its bound from HERE instead, which by construction sits above
    /// every mark stamped before the build began and below every one stamped after.
    ///
    /// Read-only and connectionless: it is called once per build, from a process that may not
    /// hold the engine. A database that does not exist yet, or predates the counter, reports
    /// what its surviving rows imply.
    pub fn persisted_mark_seq(path: &Path) -> Result<i64, SearchError> {
        // A database that was never created has issued nothing — the ordinary state of a cold
        // workspace, not a failure worth reporting to a caller that would only log it.
        if !path.exists() {
            return Ok(0);
        }
        // Read-only and NOT URI-interpreted: this takes a filesystem path, and a workspace whose
        // path happens to contain `?` must not have it read as a URI query.
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // Only "no such row" reads as zero. A busy database, a schema that is not there yet, or
        // any other failure is REPORTED: swallowing it as zero would silently hand the caller a
        // bound below another writer's marks, and a mark no bound covers is never consumed.
        let counter: i64 = conn
            .query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'mark_seq'", [], |r| {
                r.get(0)
            })
            .optional()?
            .unwrap_or(0);
        let rows_max: i64 = conn
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM context_dirty", [], |r| r.get(0))
            .optional()?
            .unwrap_or(0);
        Ok(counter.max(rows_max))
    }

    /// Record that `path`'s stored `graph_context` is stale (a metadata `.xml` it owns
    /// or reads changed), so a later reindex/embed pass re-renders it. A hint only: it
    /// carries no foreign key, and re-marking an already-dirty path is a cheap upsert that
    /// bumps the row's monotonic `seq`.
    /// Mark one file context-dirty and return the mark's `seq`.
    pub fn mark_context_dirty(
        &self,
        collection: &str,
        root_id: &str,
        path: &str,
    ) -> Result<i64, SearchError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // Allocation and row land in ONE transaction: a seq that committed while its row
        // did not would let a build capture a bound above a mark that only becomes visible
        // afterwards, and that mark would then be cleared against a graph predating it.
        let tx = self.conn.unchecked_transaction()?;
        let seq = Self::next_mark_seq(&tx)?;
        tx.execute(
            "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(root_id, path, collection) DO UPDATE SET marked_at = ?4, seq = ?5",
            params![root_id, path, collection, now, seq],
        )?;
        tx.commit()?;
        self.observe_mark_seq(seq);
        Ok(seq)
    }

    /// Mark every indexed file in `collection` context-dirty (a configuration-root `.xml`
    /// or the extension topology changed: conservatively assume any module's context
    /// could shift). Bounded by the file count, one upsert per path, all stamped with a
    /// single mark `seq` (the whole batch is one drift event). Returns the number of
    /// files marked and that shared `seq`, so a caller that immediately consumes the
    /// batch can bound its clear to exactly these marks and nothing stamped later.
    pub fn mark_collection_context_dirty(
        &self,
        collection: &str,
    ) -> Result<(usize, i64), SearchError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let tx = self.conn.unchecked_transaction()?;
        let seq = Self::next_mark_seq(&tx)?;
        let count = tx.execute(
            "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
             SELECT root_id, path, collection, ?2, ?3 FROM files WHERE collection = ?1
             ON CONFLICT(root_id, path, collection) DO UPDATE SET marked_at = ?2, seq = ?3",
            params![collection, now, seq],
        )?;
        tx.commit()?;
        self.observe_mark_seq(seq);
        Ok((count, seq))
    }

    /// Mark every indexed file in `collection` context-dirty AT `stamp_seq`, leaving alone any
    /// row that already carries a fresher stamp. Returns the number of rows written.
    ///
    /// This is the topology variant of [`Self::mark_collection_context_dirty`], and the
    /// difference is the whole point. A topology re-render is performed against a build that
    /// reflects the workspace as of `stamp_seq`, so that is the stamp its rows deserve — and a
    /// row stamped ABOVE it belongs to a drift that build does NOT reflect. Stamping the batch
    /// with a fresh (higher) seq would overwrite such a row and then sweep it into the same
    /// bounded clear, re-rendering that file against a graph predating its drift and losing the
    /// mark that would have fixed it later.
    pub fn mark_collection_context_dirty_at(
        &self,
        collection: &str,
        stamp_seq: i64,
    ) -> Result<usize, SearchError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let count = self.conn.execute(
            "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
             SELECT root_id, path, collection, ?2, ?3 FROM files WHERE collection = ?1
             ON CONFLICT(root_id, path, collection) DO UPDATE SET marked_at = ?2, seq = ?3
             WHERE context_dirty.seq <= ?3",
            params![collection, now, stamp_seq],
        )?;
        Ok(count)
    }

    /// The set of paths currently marked context-dirty in `collection`, regardless of
    /// mark `seq`. Used for status/assertions; the consuming refresh uses the bounded
    /// [`Self::context_dirty_paths_bounded`] variant.
    pub fn context_dirty_paths(&self, collection: &str) -> Result<HashSet<FileKey>, SearchError> {
        let mut stmt =
            self.conn.prepare("SELECT root_id, path FROM context_dirty WHERE collection = ?1")?;
        let rows = stmt
            .query_map(params![collection], file_key_row)?
            .collect::<Result<HashSet<FileKey>, _>>()?;
        Ok(rows)
    }

    /// The paths marked context-dirty in `collection` at or below `seq_bound` — the marks a
    /// graph build that captured `seq_bound` at its start is allowed to consume. Marks
    /// stamped after the build started (`seq > seq_bound`) are excluded and left for a later
    /// build's publish.
    pub fn context_dirty_paths_bounded(
        &self,
        collection: &str,
        seq_bound: i64,
    ) -> Result<HashSet<FileKey>, SearchError> {
        let mut stmt = self.conn.prepare(
            "SELECT root_id, path FROM context_dirty WHERE collection = ?1 AND seq <= ?2",
        )?;
        let rows = stmt
            .query_map(params![collection, seq_bound], file_key_row)?
            .collect::<Result<HashSet<FileKey>, _>>()?;
        Ok(rows)
    }

    /// Whether a context-dirty mark newer than `seq_bound` remains unconsumed.
    pub(crate) fn has_context_dirty_after(
        &self,
        collection: &str,
        seq_bound: i64,
    ) -> Result<bool, SearchError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM context_dirty WHERE collection = ?1 AND seq > ?2)",
            params![collection, seq_bound],
            |row| row.get(0),
        )?)
    }

    /// Clear one path's context-dirty mark (a reindex/embed pass re-rendered it).
    pub fn clear_context_dirty(
        &self,
        collection: &str,
        root_id: &str,
        path: &str,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "DELETE FROM context_dirty WHERE collection = ?1 AND root_id = ?2 AND path = ?3",
            params![collection, root_id, path],
        )?;
        Ok(())
    }

    /// Clear one path's context-dirty mark ONLY when it still sits at or below `seq_bound`.
    /// If a fresher drift re-stamped the row after the build captured `seq_bound`, its `seq`
    /// now exceeds the bound and the row survives — the newer mark is not lost to this
    /// build's clear.
    pub fn clear_context_dirty_bounded(
        &self,
        collection: &str,
        root_id: &str,
        path: &str,
        seq_bound: i64,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "DELETE FROM context_dirty
             WHERE collection = ?1 AND root_id = ?2 AND path = ?3 AND seq <= ?4",
            params![collection, root_id, path, seq_bound],
        )?;
        Ok(())
    }

    /// Commit one bounded, already-rendered context-refresh slice atomically. The caller keeps
    /// slices at `WORKSPACE_APPLY_BATCH_ROWS`; the two checkpoints refresh the lease heartbeat
    /// and turn a release before commit into a full rollback of this slice.
    #[cfg(test)]
    pub(crate) fn apply_context_refresh_batch(
        &self,
        mutations: &[ContextRefreshMutation],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(usize, usize, usize), SearchError>> {
        self.apply_context_refresh_batch_with_token_layout(mutations, None, checkpoint)
    }

    pub(crate) fn apply_context_refresh_batch_with_token_layout(
        &self,
        mutations: &[ContextRefreshMutation],
        token_layout_claim: Option<&str>,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> ControlFlow<(), Result<(usize, usize, usize), SearchError>> {
        if checkpoint().is_break() {
            return ControlFlow::Break(());
        }
        let observation = Mutation::new(&self.path, Reason::ContextChanged);
        self.observed_clears.store(0, Ordering::Relaxed);
        let tx = match rusqlite::Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        ) {
            Ok(tx) => tx,
            Err(error) => return ControlFlow::Continue(Err(error.into())),
        };
        if let Err(error) = Self::match_token_layout_claim(&tx, token_layout_claim) {
            return ControlFlow::Continue(Err(error));
        }
        let marked_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0);
        let mut marked = 0;
        let mut updated = 0;
        let mut cleared = 0;
        for mutation in mutations {
            let changed = match mutation {
                ContextRefreshMutation::Mark { key, seq } => tx.execute(
                    "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
                     VALUES (?1, ?2, 'code', ?3, ?4)
                     ON CONFLICT(root_id, path, collection) DO UPDATE
                     SET marked_at = ?3, seq = ?4 WHERE context_dirty.seq <= ?4",
                    params![key.root_id, key.path, marked_at, seq],
                ),
                ContextRefreshMutation::Update { chunk_id, graph_context } => tx.execute(
                    if self.clear_observer_enabled.load(Ordering::Relaxed) {
                        "UPDATE chunks SET graph_context = ?2, embedding = bsl_observe_clear(embedding IS NOT NULL) WHERE id = ?1"
                    } else {
                        "UPDATE chunks SET graph_context = ?2, embedding = NULL WHERE id = ?1"
                    },
                    params![chunk_id, graph_context],
                ),
                ContextRefreshMutation::Clear { key, seq_bound } => tx.execute(
                    "DELETE FROM context_dirty
                     WHERE collection = 'code' AND root_id = ?1 AND path = ?2 AND seq <= ?3",
                    params![key.root_id, key.path, seq_bound],
                ),
            };
            let changed = match changed {
                Ok(changed) => changed,
                Err(error) => return ControlFlow::Continue(Err(error.into())),
            };
            match mutation {
                ContextRefreshMutation::Mark { .. } => marked += changed,
                ContextRefreshMutation::Update { .. } => updated += changed,
                ContextRefreshMutation::Clear { .. } => cleared += changed,
            }
        }
        if checkpoint().is_break() {
            if tx.rollback().is_ok() {
                observation.finish(Outcome::Cancelled, Counts::default());
            }
            return ControlFlow::Break(());
        }
        match tx.commit() {
            Ok(()) => {
                observation.finish(
                    Outcome::Committed,
                    Counts {
                        sqlite_vectors_removed: self
                            .clear_observer_enabled
                            .load(Ordering::Relaxed)
                            .then(|| self.observed_clears.load(Ordering::Relaxed)),
                        ..Counts::default()
                    },
                );
                ControlFlow::Continue(Ok((marked, updated, cleared)))
            }
            Err(error) => ControlFlow::Continue(Err(error.into())),
        }
    }

    pub(crate) fn apply_workspace_drift_batch(
        &self,
        removed: &[FileKey],
        context: &[FileKey],
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<(), WorkspaceDriftStoreOutcome>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let observation = Mutation::new(&self.path, Reason::FileDeleted);
        let mut counts = Counts::default();
        let tx = self.conn.unchecked_transaction()?;
        let mut removed_chunk_ids = Vec::new();
        for key in removed {
            let mut stmt = tx.prepare(
                "SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id
                 WHERE f.collection = 'code' AND f.root_id = ?1 AND f.path = ?2",
            )?;
            removed_chunk_ids.extend(
                stmt.query_map(params![key.root_id, key.path], |row| row.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?,
            );
            tx.execute(
                "DELETE FROM overlay_fingerprint_cache WHERE root_id = ?1 AND path = ?2",
                params![key.root_id, key.path],
            )?;
            tx.execute(
                "DELETE FROM chunks_fts WHERE rowid IN (
                     SELECT c.id FROM chunks c JOIN files f ON f.id = c.file_id
                     WHERE f.collection = 'code' AND f.root_id = ?1 AND f.path = ?2
                 )",
                params![key.root_id, key.path],
            )?;
            observe_count(
                &tx,
                "SELECT COUNT(*) FROM chunks WHERE embedding IS NOT NULL AND file_id IN (SELECT id FROM files WHERE collection = 'code' AND root_id = ?1 AND path = ?2)",
                params![key.root_id, key.path],
                &mut counts.sqlite_vectors_removed,
            );
            tx.execute(
                "DELETE FROM files WHERE collection = 'code' AND root_id = ?1 AND path = ?2",
                params![key.root_id, key.path],
            )?;
        }
        let context_mark_seq = if context.is_empty() {
            None
        } else {
            let seq = Self::next_mark_seq(&tx)?;
            let marked_at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            let mut stmt = tx.prepare(
                "INSERT INTO context_dirty (root_id, path, collection, marked_at, seq)
                 VALUES (?1, ?2, 'code', ?3, ?4)
                 ON CONFLICT(root_id, path, collection) DO UPDATE SET marked_at = ?3, seq = ?4",
            )?;
            for key in context {
                stmt.execute(params![key.root_id, key.path, marked_at, seq])?;
            }
            Some(seq)
        };
        if checkpoint().is_break() {
            if tx.rollback().is_ok() {
                observation.finish(Outcome::Cancelled, Counts::default());
            }
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        observation.finish(Outcome::Committed, counts);
        Ok(ControlFlow::Continue(WorkspaceDriftStoreOutcome {
            removed_chunk_ids,
            context_mark_seq,
        }))
    }
}
