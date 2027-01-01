use super::*;
use crate::lexical::{fts5_match_query, query_terms, Bm25};

/// Row of the `_data` table of an FTS5 index that holds its totals: the number of rows, then the
/// number of tokens of every column, each a varint. An index that never had a row stores nothing.
const TOTALS_ROWID: i64 = 1;

impl Store {
    /// The statistics behind the `rank` of [`Store::text_search`], for ranking documents that
    /// are not in the index yet.
    pub(crate) fn bm25(&self, query: &str) -> Result<Bm25, SearchError> {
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
        Ok(Bm25::new(rows, columns.iter().sum(), terms))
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
}
