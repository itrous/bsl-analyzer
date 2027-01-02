use super::*;

impl Store {
    /// Whether a manifest header is persisted — the same validity rule
    /// [`Self::load_baseline_manifest_fingerprints`] keys on, asked without loading the rows.
    pub fn has_baseline_manifest(&self) -> Result<bool, SearchError> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM baseline_manifest WHERE id = 1)",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0)
    }

    /// One key's manifest fingerprint, looked up by its primary key.
    pub fn manifest_fingerprint(
        &self,
        collection: &str,
        key: &FileKey,
    ) -> Result<Option<String>, SearchError> {
        Ok(self
            .conn
            .query_row(
                "SELECT file_fingerprint FROM baseline_manifest_files
                 WHERE collection = ?1 AND root_id = ?2 AND path = ?3",
                params![collection, key.root_id, key.path],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Phase C of a point refresh (see [`crate::point_refresh`]): ONE immediate transaction that
    /// re-checks the baseline version it was prepared against and retracts at most one
    /// fingerprint row per key. Waits at most `busy` for the writer lock and gives the batch
    /// back rather than waiting out the operational budget under the caller's locks.
    pub(crate) fn commit_point_refresh(
        &self,
        expected_version: i64,
        retract: &[FileKey],
        busy: std::time::Duration,
    ) -> Result<PointCommit, SearchError> {
        self.conn.busy_timeout(busy)?;
        let outcome = self.commit_point_refresh_once(expected_version, retract);
        self.conn.busy_timeout(DEFAULT_BUSY_TIMEOUT)?;
        outcome
    }

    pub(super) fn commit_point_refresh_once(
        &self,
        expected_version: i64,
        retract: &[FileKey],
    ) -> Result<PointCommit, SearchError> {
        #[cfg(test)]
        POINT_SQL.with(|sql| sql.set((sql.get().0 + 1, sql.get().1, sql.get().2)));
        match self.conn.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {}
            Err(error) if sqlite_busy(&error) => return Ok(PointCommit::Busy),
            Err(error) => return Err(error.into()),
        }
        let applied = (|| -> Result<PointCommit, SearchError> {
            #[cfg(test)]
            POINT_SQL.with(|sql| sql.set((sql.get().0, sql.get().1 + 1, sql.get().2)));
            let version: i64 = self.conn.query_row(
                "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'baseline_version'",
                [],
                |row| row.get(0),
            )?;
            if version != expected_version {
                return Ok(PointCommit::VersionMoved);
            }
            for key in retract {
                #[cfg(test)]
                POINT_SQL.with(|sql| sql.set((sql.get().0, sql.get().1, sql.get().2 + 1)));
                self.conn.execute(
                    "DELETE FROM overlay_fingerprint_cache WHERE root_id = ?1 AND path = ?2",
                    params![key.root_id, key.path],
                )?;
            }
            Ok(PointCommit::Committed)
        })();
        match applied {
            Ok(PointCommit::Committed) => match self.conn.execute_batch("COMMIT") {
                Ok(()) => Ok(PointCommit::Committed),
                Err(error) => {
                    let _ = self.conn.execute_batch("ROLLBACK");
                    if sqlite_busy(&error) {
                        Ok(PointCommit::Busy)
                    } else {
                        Err(error.into())
                    }
                }
            },
            other => {
                let _ = self.conn.execute_batch("ROLLBACK");
                other
            }
        }
    }

    /// The current `baseline_version` (see [`Self::create_baseline_version_triggers`]).
    pub fn baseline_version(&self) -> Result<i64, SearchError> {
        Ok(self.conn.query_row(
            "SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'baseline_version'",
            [],
            |row| row.get(0),
        )?)
    }

    pub fn upsert_baseline_manifest(
        &self,
        snapshot_id: &str,
        fingerprint: Option<&str>,
        manifest_files: usize,
    ) -> Result<(), SearchError> {
        let fetched_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.conn.execute(
            "INSERT INTO baseline_manifest (id, snapshot_id, fingerprint, manifest_files, fetched_at)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 snapshot_id = ?1,
                 fingerprint = ?2,
                 manifest_files = ?3,
                 fetched_at = ?4",
            params![snapshot_id, fingerprint, manifest_files as i64, fetched_at.to_string()],
        )?;
        Ok(())
    }

    pub fn save_baseline_manifest(
        &self,
        manifest: &crate::WorkspaceBaselineManifest,
    ) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.save_baseline_manifest_checkpointed(manifest, &mut checkpoint)? {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub fn save_baseline_manifest_checkpointed(
        &self,
        manifest: &crate::WorkspaceBaselineManifest,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let fetched_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO baseline_manifest (id, snapshot_id, fingerprint, manifest_files, fetched_at)
             VALUES (1, ?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 snapshot_id = ?1,
                 fingerprint = ?2,
                 manifest_files = ?3,
                 fetched_at = ?4",
            params![
                manifest.snapshot_id,
                manifest.snapshot_fingerprint,
                manifest.files.len() as i64,
                fetched_at.to_string()
            ],
        )?;
        loop {
            let deleted = tx.execute(
                "DELETE FROM baseline_manifest_files WHERE rowid IN (
                     SELECT rowid FROM baseline_manifest_files LIMIT ?1
                 )",
                params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64],
            )?;
            if deleted == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                return Ok(ControlFlow::Break(()));
            }
            if deleted < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                break;
            }
        }
        {
            let mut stmt = tx.prepare(
                "INSERT INTO baseline_manifest_files
                 (root_id, collection, path, file_fingerprint)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (index, file) in manifest.files.iter().enumerate() {
                stmt.execute(params![
                    file.root_id,
                    file.collection,
                    file.path,
                    file.file_fingerprint
                ])?;
                if (index + 1).is_multiple_of(crate::engine::WORKSPACE_APPLY_BATCH_ROWS)
                    && checkpoint().is_break()
                {
                    return Ok(ControlFlow::Break(()));
                }
            }
        }
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        Ok(ControlFlow::Continue(()))
    }

    pub fn load_baseline_manifest(&self) -> Result<Option<BaselineManifestRecord>, SearchError> {
        let record = self
            .conn
            .query_row(
                "SELECT snapshot_id, fingerprint, manifest_files, fetched_at
             FROM baseline_manifest WHERE id = 1",
                [],
                |row| {
                    Ok(BaselineManifestRecord {
                        snapshot_id: row.get(0)?,
                        fingerprint: row.get(1)?,
                        manifest_files: row.get::<_, i64>(2)? as usize,
                        fetched_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(record)
    }

    pub fn load_baseline_manifest_fingerprints(
        &self,
        collection: &str,
    ) -> Result<Option<HashMap<FileKey, String>>, SearchError> {
        crate::point_refresh::forbidden_under_a_bounded_publication("loading the whole manifest");
        let has_manifest = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM baseline_manifest WHERE id = 1)",
            [],
            |row| row.get::<_, i64>(0),
        )? != 0;
        if !has_manifest {
            return Ok(None);
        }

        let mut stmt = self.conn.prepare(
            "SELECT root_id, path, file_fingerprint
             FROM baseline_manifest_files
             WHERE collection = ?1",
        )?;
        let rows = stmt.query_map(params![collection], |row| {
            Ok((file_key_row(row)?, row.get::<_, String>(2)?))
        })?;
        let mut fingerprints = HashMap::new();
        for row in rows {
            let (key, fingerprint) = row?;
            fingerprints.insert(key, fingerprint);
        }
        Ok(Some(fingerprints))
    }

    /// Readers key manifest validity on the header row alone
    /// (`load_baseline_manifest_fingerprints`), so the header and the file rows must
    /// never be observable half-deleted: a surviving header over an emptied files table
    /// would read back as a valid-but-empty manifest. One transaction removes both.
    pub fn clear_baseline_manifest(&self) -> Result<(), SearchError> {
        let mut checkpoint = || ControlFlow::Continue(());
        match self.clear_baseline_manifest_checkpointed(&mut checkpoint)? {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(()) => unreachable!("permit-all checkpoint cannot cancel"),
        }
    }

    pub fn clear_baseline_manifest_checkpointed(
        &self,
        checkpoint: &mut dyn FnMut() -> ControlFlow<()>,
    ) -> Result<ControlFlow<()>, SearchError> {
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        let tx = self.conn.unchecked_transaction()?;
        loop {
            let deleted = tx.execute(
                "DELETE FROM baseline_manifest_files WHERE rowid IN (
                     SELECT rowid FROM baseline_manifest_files LIMIT ?1
                 )",
                params![crate::engine::WORKSPACE_APPLY_BATCH_ROWS as i64],
            )?;
            if deleted == crate::engine::WORKSPACE_APPLY_BATCH_ROWS && checkpoint().is_break() {
                return Ok(ControlFlow::Break(()));
            }
            if deleted < crate::engine::WORKSPACE_APPLY_BATCH_ROWS {
                break;
            }
        }
        tx.execute("DELETE FROM baseline_manifest WHERE id = 1", [])?;
        if checkpoint().is_break() {
            return Ok(ControlFlow::Break(()));
        }
        tx.commit()?;
        Ok(ControlFlow::Continue(()))
    }

    /// The persisted manifest header, but only when the `baseline_manifest_files` rows
    /// agree with the count recorded in it. The header is what downstream readers trust,
    /// while the file rows are what overlay diffing actually consumes — a database where
    /// the two disagree (a half-clear written by an older binary, manual surgery) must
    /// not be reused as a warm-boot cache. A mismatch reads as "no manifest".
    pub fn load_coherent_baseline_manifest(
        &self,
    ) -> Result<Option<BaselineManifestRecord>, SearchError> {
        let Some(record) = self.load_baseline_manifest()? else {
            return Ok(None);
        };
        let file_rows: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM baseline_manifest_files", [], |row| row.get(0))?;
        if file_rows as usize != record.manifest_files {
            return Ok(None);
        }
        Ok(Some(record))
    }

    /// Record the key one spelling of a workspace file resolves to.
    ///
    /// The inverse of attribution, kept because attribution cannot be redone once the links
    /// are gone: a removal arrives as the path the watcher saw, and ranking the roots then
    /// may name a different file, or none (github#192). Re-recording a spelling replaces the
    /// record — a link replaced by a regular file moves its spelling to the new key, while
    /// the old key, if its file still lives, keeps its own record under its own spelling.
    pub fn record_path_spelling(
        &self,
        spelling: &str,
        key: &FileKey,
        collection: &str,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "INSERT INTO path_spellings (spelling, root_id, path, collection)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(spelling) DO UPDATE SET root_id = ?2, path = ?3, collection = ?4",
            params![spelling, key.root_id, key.path, collection],
        )?;
        Ok(())
    }

    /// [`Self::record_path_spelling`] for a batch, in one transaction. A spelling repeated
    /// within the batch keeps the LAST key: the walk can reach one file through two roots and
    /// records both, and the final attribution is the one a removal has to find.
    pub fn record_path_spellings(
        &self,
        collection: &str,
        records: &[(String, FileKey)],
    ) -> Result<(), SearchError> {
        if records.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for (spelling, key) in records {
            tx.execute(
                "INSERT INTO path_spellings (spelling, root_id, path, collection)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(spelling) DO UPDATE SET root_id = ?2, path = ?3, collection = ?4",
                params![spelling, key.root_id, key.path, collection],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop every spelling recorded for one key — called when the key itself is removed, so
    /// the journal is bounded by the keys that still exist rather than by every path the store
    /// has ever seen (github#192).
    pub fn forget_path_spellings_for_key(
        &self,
        root_id: &str,
        path: &str,
        collection: &str,
    ) -> Result<(), SearchError> {
        self.conn.execute(
            "DELETE FROM path_spellings WHERE root_id = ?1 AND path = ?2 AND collection = ?3",
            params![root_id, path, collection],
        )?;
        Ok(())
    }

    /// The key a spelling was last recorded under, if any.
    pub fn path_spelling_key(
        &self,
        spelling: &str,
        collection: &str,
    ) -> Result<Option<FileKey>, SearchError> {
        let key = self
            .conn
            .query_row(
                "SELECT root_id, path FROM path_spellings WHERE spelling = ?1 AND collection = ?2",
                params![spelling, collection],
                file_key_row,
            )
            .optional()?;
        Ok(key)
    }

    /// The keys recorded under every spelling strictly inside `prefix` — the journal answer
    /// for a removed directory, whose files the drain cannot name one by one.
    ///
    /// Matched by whole component (the caller passes a directory, the pattern adds the
    /// platform separator), so `Dir.bak` is not inside `Dir`. `LIKE` is case-insensitive for
    /// ASCII by default, which makes the radius a little wider on case-sensitive filesystems —
    /// every answer is gated by the absence proof, so the extra candidates only cost a stat —
    /// and means the scan walks the journal rather than using its index.
    pub fn path_spellings_under(
        &self,
        prefix: &str,
        collection: &str,
    ) -> Result<Vec<FileKey>, SearchError> {
        // The separator is appended ESCAPED like every other metacharacter: an unescaped one
        // would fuse with the trailing `%` and turn it into a literal.
        let mut pattern = String::with_capacity(prefix.len() + 8);
        for character in prefix.chars().chain(std::iter::once(std::path::MAIN_SEPARATOR)) {
            match character {
                '\\' | '%' | '_' => {
                    pattern.push('\\');
                    pattern.push(character);
                }
                _ => pattern.push(character),
            }
        }
        pattern.push('%');
        let mut stmt = self.conn.prepare(
            "SELECT root_id, path FROM path_spellings
             WHERE collection = ?1 AND spelling LIKE ?2 ESCAPE '\\'",
        )?;
        let rows = stmt.query_map(params![collection, pattern], file_key_row)?;
        let mut keys = Vec::new();
        for row in rows {
            keys.push(row?);
        }
        Ok(keys)
    }
}
