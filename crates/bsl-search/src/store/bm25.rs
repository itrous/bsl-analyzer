use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use super::*;
use crate::domain::IndexedDocument;
use crate::lexical::{fts5_match_query, query_terms, Bm25, CorpusStats};

/// Row of the `_data` table of an FTS5 index that holds its totals: the number of rows, then the
/// number of tokens of every column, each a varint. An index that never had a row stores nothing.
const TOTALS_ROWID: i64 = 1;

/// Maximum number of `(root_id, path)` pairs bound in one batched hidden-chunk query (2 SQLite
/// bind parameters per pair, well below `SQLITE_MAX_VARIABLE_NUMBER`).
const HIDDEN_PATH_BATCH_SIZE: usize = 200;

/// Top persisted `code` chunks and visible-corpus [`Bm25`] read from one SQLite read snapshot.
pub(crate) struct VisibleCodeSearch {
    pub(crate) persisted: Vec<(f64, ChunkInfo)>,
    pub(crate) bm25: Bm25,
}

/// Candidate kept in a bounded max-heap of size `limit`: the largest (worst) candidate sits at
/// the top so `pop()` evicts the worst entry and `into_sorted_vec()` yields exact ascending
/// `(rank, root_id, path, line_start, symbol_name)` order.
struct RankedCandidate {
    rank: f64,
    root_id: String,
    path: String,
    line_start: u32,
    symbol_name: String,
    chunk_id: i64,
}

impl Ord for RankedCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.rank
            .total_cmp(&other.rank)
            .then_with(|| self.root_id.cmp(&other.root_id))
            .then_with(|| self.path.cmp(&other.path))
            .then_with(|| self.line_start.cmp(&other.line_start))
            .then_with(|| self.symbol_name.cmp(&other.symbol_name))
            .then_with(|| self.chunk_id.cmp(&other.chunk_id))
    }
}

impl PartialOrd for RankedCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for RankedCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for RankedCandidate {}

impl Store {
    /// The statistics behind the `rank` of [`Store::text_search`], for ranking documents that
    /// are not in the index yet. Executed inside one SQLite read snapshot so `rows`, `tokens`,
    /// and per-term `holders` are always consistent under concurrent WAL writes.
    #[cfg(test)]
    pub(crate) fn bm25(&self, query: &str) -> Result<Bm25, SearchError> {
        let _read = self.conn.unchecked_transaction()?;
        Ok(Bm25::from_corpus_stats(self.corpus_stats_in_tx(query, None)?))
    }

    /// Computes visible-corpus BM25 (`chunks_fts` minus `hidden_paths` plus `overlay_documents`)
    /// and selects the top-`limit` surviving persisted `code` chunks under that exact visible
    /// corpus, all within a single SQLite read snapshot.
    pub(crate) fn visible_code_search(
        &self,
        query: &str,
        limit: usize,
        hidden_paths: &HashSet<FileKey>,
        overlay_documents: &[IndexedDocument],
    ) -> Result<VisibleCodeSearch, SearchError> {
        if limit == 0 {
            return Ok(VisibleCodeSearch { persisted: Vec::new(), bm25: Bm25::empty() });
        }
        let Some(match_query) = fts5_match_query(query) else {
            return Ok(VisibleCodeSearch { persisted: Vec::new(), bm25: Bm25::empty() });
        };

        let _read = self.conn.unchecked_transaction()?;
        let mut stats = self.corpus_stats_in_tx(query, Some(hidden_paths))?;
        stats.add_documents(overlay_documents.iter());
        let bm25 = Bm25::from_corpus_stats(stats);

        let hidden_refs: HashSet<(&str, &str)> =
            hidden_paths.iter().map(|k| (k.root_id.as_str(), k.path.as_str())).collect();

        let mut stmt = self.conn.prepare(
            "SELECT chunks_fts.rowid, chunks_fts.rank, f.root_id, f.path,
                    c.line_start, c.symbol_name, c.text
             FROM chunks_fts
             JOIN chunks c ON c.id = chunks_fts.rowid
             JOIN files f ON f.id = c.file_id
             WHERE chunks_fts MATCH ?1 AND f.collection = 'code'",
        )?;

        let mut heap: BinaryHeap<RankedCandidate> = BinaryHeap::with_capacity(limit + 1);
        let mut rows = stmt.query([match_query])?;
        while let Some(row) = rows.next()? {
            let root_id: String = row.get(2)?;
            let path: String = row.get(3)?;
            if !hidden_refs.is_empty() && hidden_refs.contains(&(root_id.as_str(), path.as_str())) {
                continue;
            }
            let chunk_id: i64 = row.get(0)?;
            let fts_rank: f64 = row.get(1)?;
            let line_start: u32 = row.get(4)?;
            let symbol_name: String = row.get(5)?;
            let text: String = row.get(6)?;
            let rank = bm25.rank_fields(&symbol_name, &text).unwrap_or(fts_rank);
            let candidate =
                RankedCandidate { rank, root_id, path, line_start, symbol_name, chunk_id };
            if heap.len() < limit {
                heap.push(candidate);
            } else if let Some(worst) = heap.peek() {
                if &candidate < worst {
                    heap.pop();
                    heap.push(candidate);
                }
            }
        }
        drop(rows);
        drop(stmt);

        let winners = heap.into_sorted_vec();
        let ids: Vec<i64> = winners.iter().map(|w| w.chunk_id).collect();
        let infos = self.chunks_by_ids(&ids)?;
        let mut persisted = Vec::with_capacity(winners.len());
        for winner in winners {
            if let Some(info) = infos.get(&winner.chunk_id).cloned() {
                persisted.push((winner.rank, info));
            }
        }

        Ok(VisibleCodeSearch { persisted, bm25 })
    }

    fn corpus_stats_in_tx(
        &self,
        query: &str,
        hidden_code_paths: Option<&HashSet<FileKey>>,
    ) -> Result<CorpusStats, SearchError> {
        // SQL reaches these totals only through an auxiliary function written in C; counting the
        // tokens over again would read the whole index.
        let totals: Option<Vec<u8>> = self
            .conn
            .query_row("SELECT block FROM chunks_fts_data WHERE id = ?1", [TOTALS_ROWID], |row| {
                row.get(0)
            })
            .optional()?;
        let totals = varints(&totals.unwrap_or_default());
        let (rows, columns) =
            totals.split_first().map_or((0, &[][..]), |(rows, rest)| (*rows, rest));

        let mut holders =
            self.conn.prepare("SELECT count(*) FROM chunks_fts WHERE chunks_fts MATCH ?1")?;
        let mut terms = Vec::new();
        for term in query_terms(query) {
            let Some(phrase) = fts5_match_query(term) else { continue };
            terms.push((term, holders.query_row([phrase], |row| row.get::<_, i64>(0))? as u64));
        }
        let mut stats = CorpusStats::new(rows, columns.iter().sum(), terms);

        if let Some(hidden) = hidden_code_paths.filter(|h| !h.is_empty()) {
            let hidden_keys: Vec<&FileKey> = hidden.iter().collect();
            for batch in hidden_keys.chunks(HIDDEN_PATH_BATCH_SIZE) {
                let predicates = (0..batch.len())
                    .map(|_| "(f.root_id = ? AND f.path = ?)")
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let sql = format!(
                    "SELECT fts.symbol_name, fts.text
                     FROM chunks c
                     JOIN files f ON f.id = c.file_id
                     JOIN chunks_fts fts ON fts.rowid = c.id
                     WHERE f.collection = 'code' AND ({predicates})"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let mut params_vec: Vec<&str> = Vec::with_capacity(batch.len() * 2);
                for key in batch {
                    params_vec.push(key.root_id.as_str());
                    params_vec.push(key.path.as_str());
                }
                let mut rows = stmt.query(rusqlite::params_from_iter(params_vec))?;
                while let Some(row) = rows.next()? {
                    let symbol_name: String = row.get(0)?;
                    let text: String = row.get(1)?;
                    stats.subtract_document(&symbol_name, &text);
                }
            }
        }

        Ok(stats)
    }
}

/// SQLite varints: seven bits a byte, the high bit set on all but the last one. The ninth byte
/// of the longest form, which takes 2^56 tokens to reach, is not told apart.
fn varints(bytes: &[u8]) -> Vec<u64> {
    let mut values = Vec::new();
    let mut value = 0u64;
    for byte in bytes {
        value = (value << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            values.push(std::mem::take(&mut value));
        }
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every indexed document gets from memory the rank FTS5 gives it, rare and common terms,
    /// phrases and repeated words included.
    #[test]
    fn a_document_has_the_same_rank_in_memory_as_in_the_index() {
        let filler = |words: usize| "Итог = Итог + Строка.Сумма;\n".repeat(words);
        let texts = [
            ("Короткий", "\tА = Остаток;".to_owned()),
            ("Средний", "\tОстаток = Остаток_Склад + Общий.Остаток(1);".to_owned()),
            ("Длинный", format!("\tОстаток = 1;\n{}\tБ = Остаток;", filler(60))),
            ("Остаток", "\tВозврат;".to_owned()),
            ("Прочий", filler(10)),
            ("Редкий", "\tА = Общий.Остаток(ДатаСреза);".to_owned()),
            ("Пустой", String::new()),
            ("Ещё", "\tСообщить(1);".to_owned()),
            ("Другой", "\tСообщить(2);".to_owned()),
        ];
        let dir = stdx::test_temp::tempdir().unwrap();
        for (name, body) in &texts {
            let text = format!("Процедура {name}()\n{body}\nКонецПроцедуры\n");
            std::fs::write(dir.path().join(format!("{name}.bsl")), text).unwrap();
        }
        let mut engine = crate::SearchEngine::fts_only(&dir.path().join("s.db")).unwrap();
        engine.index_directory_fts(dir.path()).unwrap();
        let store = engine.store();

        for query in ["Остаток", "остаток датасреза", "Общий.Остаток", "Сумма Остаток Нет", "Ещё"]
        {
            let persisted = store.text_search(query, 50, Some("code")).unwrap();
            assert!(!persisted.is_empty(), "{query}");
            let ids: Vec<i64> = persisted.iter().map(|row| row.chunk_id).collect();
            let chunks = store.chunks_by_ids(&ids).unwrap();
            let bm25 = store.bm25(query).unwrap();
            for row in persisted {
                let chunk = &chunks[&row.chunk_id];
                let document = crate::IndexedDocument {
                    collection: chunk.collection.clone(),
                    root_id: chunk.root_id.clone(),
                    path: chunk.file_path.clone(),
                    symbol_name: chunk.symbol_name.clone(),
                    kind: chunk.kind.clone(),
                    line_start: chunk.line_start,
                    line_end: chunk.line_end,
                    text: chunk.text.clone(),
                    content_hash: String::new(),
                    graph_context: None,
                    source_span: None,
                };
                let rank = bm25.rank(&document).expect("the index found a term of the query");
                assert!(
                    (rank - row.rank).abs() <= row.rank.abs() * 1e-9,
                    "{query} in {}: {rank} in memory, {} in the index",
                    chunk.symbol_name,
                    row.rank
                );
            }
        }
    }

    #[test]
    fn totals_of_any_size_are_read() {
        assert!(varints(&[]).is_empty());
        assert_eq!(varints(&[0x05, 0x81, 0x00, 0xff, 0x7f]), [5, 128, 16_383]);
    }

    #[test]
    fn visible_code_search_subtracts_hidden_chunks_and_respects_zero_limit() {
        let dir = stdx::test_temp::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Alpha.bsl"),
            "Процедура Alpha()\n\tОстаток = 1;\nКонецПроцедуры\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Beta.bsl"),
            "Процедура Beta()\n\tОстаток = Остаток + 1;\nКонецПроцедуры\n",
        )
        .unwrap();

        let mut engine = crate::SearchEngine::fts_only(&dir.path().join("s.db")).unwrap();
        engine.index_directory_fts(dir.path()).unwrap();
        let store = engine.store();

        let hidden = HashSet::from([FileKey::new("", "Alpha.bsl")]);
        let zero = store.visible_code_search("Остаток", 0, &hidden, &[]).unwrap();
        assert!(zero.persisted.is_empty());

        let visible = store.visible_code_search("Остаток", 10, &hidden, &[]).unwrap();
        assert_eq!(visible.persisted.len(), 1);
        assert_eq!(visible.persisted[0].1.file_path, "Beta.bsl");

        let fresh_dir = stdx::test_temp::tempdir().unwrap();
        std::fs::write(
            fresh_dir.path().join("Beta.bsl"),
            "Процедура Beta()\n\tОстаток = Остаток + 1;\nКонецПроцедуры\n",
        )
        .unwrap();
        let mut fresh_engine =
            crate::SearchEngine::fts_only(&fresh_dir.path().join("fresh.db")).unwrap();
        fresh_engine.index_directory_fts(fresh_dir.path()).unwrap();
        let fresh_hits = fresh_engine.store().text_search("Остаток", 10, Some("code")).unwrap();
        assert_eq!(fresh_hits.len(), 1);

        let rank = visible.persisted[0].0;
        assert!(
            (rank - fresh_hits[0].rank).abs() <= fresh_hits[0].rank.abs() * 1e-9,
            "hidden-adjusted rank {rank} != fresh rank {}",
            fresh_hits[0].rank
        );
    }

    #[test]
    fn text_search_tie_breaks_deterministically_with_and_without_collection_filter() {
        let mut store = Store::in_memory().unwrap();
        let make_chunk = |name: &str| Chunk {
            kind: code_chunk::ChunkKind::Procedure,
            name: name.to_owned(),
            line_start: 1,
            line_end: 3,
            text: format!("Процедура {name}()\n\tx = Needle;\nКонецПроцедуры\n"),
            annotations: Vec::new(),
            is_export: false,
        };
        store
            .reindex_file(crate::CONFIGURATION_ROOT_ID, "z.bsl", b"h1", &[make_chunk("Zeta")], None)
            .unwrap();
        store
            .reindex_file(crate::CONFIGURATION_ROOT_ID, "a.bsl", b"h2", &[make_chunk("Alfa")], None)
            .unwrap();

        let first_path = |coll: Option<&str>| {
            let hit = &store.text_search("Needle", 1, coll).unwrap()[0];
            store.chunk_by_id(hit.chunk_id).unwrap().unwrap().file_path
        };
        assert_eq!(first_path(Some("code")), "a.bsl");
        assert_eq!(first_path(None), "a.bsl");
    }
}
