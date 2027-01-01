use super::*;
use crate::worktree::{WorktreeQuery, WorktreeSharedHits};
use crate::{Embedder, SearchHit, VectorIndex};

impl Store {
    /// Open the owner's existing file for an interactive fallback. A writer that is
    /// temporarily unavailable must not hold up the session's in-memory results.
    pub fn open_worktree_reader(path: &Path) -> Result<Self, SearchError> {
        let reader = Self::open_reader(path)?;
        reader.conn.busy_timeout(crate::C_BUSY_TIMEOUT)?;
        Ok(reader)
    }

    pub(crate) fn worktree_profile_matches(
        &self,
        embedder: &Embedder,
    ) -> Result<bool, SearchError> {
        Self::reuse_profile_matches(
            &self.conn,
            embedder.storage_identity(),
            embedder.dim(),
            embedder.token_layout_claim(),
        )
    }
    /// Read only the requested manifest keys from the same publication as the backend hits.
    /// Without a content fingerprint an identically named snapshot is insufficient.
    pub fn worktree_manifest_fingerprints(
        &self,
        snapshot: &crate::Snapshot,
        keys: &HashSet<FileKey>,
    ) -> Result<HashMap<FileKey, String>, SearchError> {
        let mut result = HashMap::new();
        let Some(fingerprint) = snapshot.fingerprint.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(result);
        };
        let _read = self.conn.unchecked_transaction()?;
        if !self.load_coherent_baseline_manifest()?.is_some_and(|header| {
            header.snapshot_id == snapshot.id.0
                && header.fingerprint.as_deref() == Some(fingerprint)
        }) {
            return Ok(result);
        }
        for key in keys {
            if let Some(value) = self.manifest_fingerprint("code", key)? {
                result.insert(key.clone(), value);
            }
        }
        Ok(result)
    }

    /// Qualify lexical candidates using the hash of the file that supplied the indexed row.
    /// This also works through a read-only connection while the resident engine is busy.
    pub fn worktree_lexical_hits(
        &self,
        query: &str,
        limit: usize,
        candidate_limit: usize,
        include: impl FnMut(&FileKey, &[u8]) -> bool,
    ) -> Result<WorktreeSharedHits, SearchError> {
        self.worktree_persisted_hits(
            WorktreeQuery::Lexical(query),
            None,
            limit,
            candidate_limit,
            include,
        )
    }

    pub(crate) fn worktree_persisted_hits(
        &self,
        query: WorktreeQuery<'_>,
        semantic: Option<(&Embedder, &VectorIndex)>,
        limit: usize,
        candidate_limit: usize,
        mut include: impl FnMut(&FileKey, &[u8]) -> bool,
    ) -> Result<WorktreeSharedHits, SearchError> {
        let tx = self.conn.unchecked_transaction()?;
        // Never allow an untrusted top value to grow the native or SQLite shortlist unboundedly.
        let cap = candidate_limit.min(4096);
        let mut incomplete = false;
        let scores: Vec<(i64, f32)> = match query {
            WorktreeQuery::Lexical(text) => self
                .text_search(text, cap + 1, Some("code"))?
                .into_iter()
                .map(|r| (r.chunk_id, crate::lexical::rank_score(r.rank)))
                .collect(),
            WorktreeQuery::Semantic(vector) => {
                let Some((embedder, index)) = semantic else {
                    return Ok(WorktreeSharedHits { hits: vec![], truncated: true });
                };
                if vector.len() != embedder.dim() || !self.worktree_profile_matches(embedder)? {
                    return Ok(WorktreeSharedHits { hits: vec![], truncated: true });
                }
                index.search(vector, cap + 1)?.into_iter().map(|r| (r.chunk_id, r.score)).collect()
            }
        };
        incomplete |= scores.len() > cap;
        let mut metadata =
            self.chunks_by_ids(&scores.iter().take(cap).map(|(id, _)| *id).collect::<Vec<_>>())?;
        let mut embedding = tx.prepare_cached(
            "SELECT embedding FROM chunks WHERE id = ?1 AND COALESCE(graph_context,'') = ''",
        )?;
        let mut hits = Vec::new();
        for (id, mut score) in scores.into_iter().take(cap) {
            let Some(info) = metadata.remove(&id) else {
                incomplete = true;
                continue;
            };
            if info.collection != "code" {
                continue;
            }
            let key = FileKey::new(&info.root_id, &info.file_path);
            let Some(hash) = self.file_hash(&key.root_id, &key.path)? else {
                incomplete = true;
                continue;
            };
            if !include(&key, &hash) {
                incomplete = true;
                continue;
            }
            if let WorktreeQuery::Semantic(query) = query {
                // A stale native id may now name a different row. Only a vector read alongside
                // the row can score its text; foreign graph context cannot qualify its score.
                let blob: Option<Vec<u8>> =
                    embedding.query_row([id], |row| row.get(0)).optional()?.flatten();
                let Some(blob) = blob.filter(|b| b.len() == size_of_val(query)) else {
                    incomplete = true;
                    continue;
                };
                let vector: Vec<_> =
                    blob.as_chunks::<4>().0.iter().copied().map(f32::from_le_bytes).collect();
                score = crate::workspace_overlay::cosine_similarity(query, &vector);
                if !score.is_finite() {
                    incomplete = true;
                    continue;
                }
            }
            hits.push(SearchHit {
                collection: info.collection,
                root_id: info.root_id,
                file_path: info.file_path,
                symbol_name: info.symbol_name,
                kind: info.kind,
                text: info.text,
                line_start: info.line_start,
                line_end: info.line_end,
                source_span: info.source_span,
                score,
            });
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score));
        incomplete |= hits.len() > limit;
        hits.truncate(limit);
        Ok(WorktreeSharedHits { hits, truncated: incomplete })
    }
}
