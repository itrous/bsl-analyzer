use std::collections::HashSet;

use super::*;
use crate::engine::SearchHit;
use crate::lexical::{fts5_match_query, query_terms, rank_score, Bm25, CorpusStats};

/// Row of the `_data` table of an FTS5 index that holds its totals: the number of rows, then the
/// number of tokens of every column, each a varint. An index that never had a row stores nothing.
const TOTALS_ROWID: i64 = 1;

impl Store {
    /// The statistics behind the `rank` of [`Store::text_search`], for ranking documents that
    /// are not in the index yet. Executed inside one SQLite read snapshot so `rows`, `tokens`,
    /// and per-term `holders` are always consistent under concurrent WAL writes.
    #[cfg(test)]
    pub(crate) fn bm25(&self, query: &str) -> Result<Bm25, SearchError> {
        let _read = self.conn.unchecked_transaction()?;
        Ok(Bm25::from_corpus_stats(self.corpus_stats_in_tx(query, None)?))
    }

    /// Reads persisted `code` hits (excluding `hidden_paths`) and, when `collect_stats` is true,
    /// the visible persisted corpus BM25 statistics (subtracting chunks belonging to
    /// `hidden_paths`) within a single SQLite read transaction.
    pub(crate) fn ranked_code_hits_with_corpus_stats(
        &self,
        query: &str,
        limit: usize,
        hidden_paths: &HashSet<FileKey>,
        collect_stats: bool,
    ) -> Result<(Vec<(f64, SearchHit)>, Option<CorpusStats>), SearchError> {
        let _read = self.conn.unchecked_transaction()?;
        let results = self.text_search(query, limit, Some("code"))?;
        let ids: Vec<i64> = results.iter().map(|result| result.chunk_id).collect();
        let infos = self.chunks_by_ids(&ids)?;
        let mut hits = Vec::with_capacity(results.len());
        for result in results {
            if let Some(info) = infos.get(&result.chunk_id).cloned() {
                if hidden_paths.contains(&FileKey::new(&info.root_id, &info.file_path)) {
                    continue;
                }
                let hit = SearchHit {
                    collection: info.collection,
                    root_id: info.root_id,
                    file_path: info.file_path,
                    symbol_name: info.symbol_name,
                    kind: info.kind,
                    text: info.text,
                    line_start: info.line_start,
                    line_end: info.line_end,
                    score: rank_score(result.rank),
                    source_span: info.source_span,
                };
                hits.push((result.rank, hit));
            }
        }
        let stats = if collect_stats && !query_terms(query).is_empty() {
            Some(self.corpus_stats_in_tx(query, Some(hidden_paths))?)
        } else {
            None
        };
        Ok((hits, stats))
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
            let mut stmt = self.conn.prepare(
                "SELECT fts.symbol_name, fts.text
                 FROM chunks c
                 JOIN files f ON f.id = c.file_id
                 JOIN chunks_fts fts ON fts.rowid = c.id
                 WHERE f.collection = 'code' AND f.root_id = ?1 AND f.path = ?2",
            )?;
            let mut hidden_chunks: Vec<(String, String)> = Vec::new();
            for key in hidden {
                let rows = stmt.query_map(params![key.root_id, key.path], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                for row in rows {
                    hidden_chunks.push(row?);
                }
            }
            stats.subtract(hidden_chunks.iter().map(|(s, t)| (s.as_str(), t.as_str())));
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
    fn ranked_code_hits_skips_stats_when_not_requested_and_subtracts_hidden_chunks() {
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
        let (hits_no_stats, stats_none) =
            store.ranked_code_hits_with_corpus_stats("Остаток", 10, &hidden, false).unwrap();
        assert!(stats_none.is_none());
        assert_eq!(hits_no_stats.len(), 1);
        assert_eq!(hits_no_stats[0].1.file_path, "Beta.bsl");

        let (hits_with_stats, stats_some) =
            store.ranked_code_hits_with_corpus_stats("Остаток", 10, &hidden, true).unwrap();
        assert_eq!(hits_with_stats.len(), 1);
        let bm25_after_hide = Bm25::from_corpus_stats(stats_some.expect("stats collected"));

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

        let beta = &hits_with_stats[0].1;
        let rank = bm25_after_hide.rank_fields(&beta.symbol_name, &beta.text).unwrap();
        assert!(
            (rank - fresh_hits[0].rank).abs() <= fresh_hits[0].rank.abs() * 1e-9,
            "hidden-adjusted rank {rank} != fresh rank {}",
            fresh_hits[0].rank
        );
    }
}
