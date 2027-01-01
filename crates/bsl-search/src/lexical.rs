use crate::domain::IndexedDocument;
use crate::engine::SearchHit;

/// Split a raw user query into searchable terms: whitespace-separated tokens that contain at
/// least one alphanumeric character, with case-insensitive duplicates collapsed (first spelling
/// kept). Punctuation-only fragments are dropped so they cannot produce empty or syntactically
/// invalid backend queries; deduplication stops a repeated word from emitting redundant OR arms
/// or double-counting toward the in-memory breadth bonus. This is the shared tokenisation behind
/// every lexical backend (SQLite FTS5, Postgres `plainto_tsquery`, and the in-memory overlay
/// matcher) so a multi-term query behaves the same everywhere.
pub(crate) fn query_terms(query: &str) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    query
        .split_whitespace()
        .filter(|term| term.chars().any(char::is_alphanumeric))
        .filter(|term| seen.insert(term.to_lowercase()))
        .collect()
}

/// Build an FTS5 `MATCH` expression that OR-joins each query term as its own quoted string token.
///
/// Quoting neutralises FTS5 operators and punctuation inside a term; OR-joining the terms — rather
/// than wrapping the whole query as one phrase — lets any single term surface a chunk while FTS5's
/// bm25 rank still lifts chunks that match more of the terms. Wrapping the entire query in one
/// quoted phrase (the previous behaviour) required an exact contiguous match, so any multi-word
/// query collapsed the lexical branch to zero hits. Returns `None` when the query has no usable
/// term.
pub(crate) fn fts5_match_query(query: &str) -> Option<String> {
    let expr = query_terms(query)
        .into_iter()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    if expr.is_empty() {
        None
    } else {
        Some(expr)
    }
}

pub(crate) fn lexical_hits_for_documents<'a>(
    documents: impl Iterator<Item = &'a IndexedDocument>,
    query: &str,
    limit: usize,
) -> Vec<SearchHit> {
    let mut scores: Vec<_> = documents
        .filter_map(|document| lexical_score(document, query).map(|score| (document, score)))
        .collect();
    scores.sort_by(|lhs, rhs| rhs.1.total_cmp(&lhs.1));
    scores
        .into_iter()
        .take(limit)
        .map(|(document, score)| SearchHit::from_document(document, score))
        .collect()
}

/// Matches SQLite FTS5's `sqlite3Fts5UnicodeIsdiacritic`: only combining marks in the two
/// `U+0300..=U+0331` bitmasks are silently dropped inside a token; all other Unicode marks
/// (such as Arabic vowel points, `U+0305`, `U+0338`, `U+FE0F`) act as word separators in
/// `unicode61`.
fn is_fts5_unicode61_diacritic(ch: char) -> bool {
    const MASK0: u32 = 0x0802_9FDF;
    const MASK1: u32 = 0x0003_61F8;
    let code = ch as u32;
    if !(768..=817).contains(&code) {
        return false;
    }
    if code < 768 + 32 {
        (MASK0 & (1 << (code - 768))) != 0
    } else {
        (MASK1 & (1 << (code - 768 - 32))) != 0
    }
}

/// Case-folds and removes single Latin diacritics plus FTS5 `unicode61` diacritic marks to match
/// SQLite FTS5's default `unicode61` (`remove_diacritics 1`) tokenizer: precomposed Latin letters
/// with a single `unicode61` diacritic fold to their lowercase ASCII base, standalone `unicode61`
/// diacritic marks are dropped without splitting tokens, other combining marks remain as word
/// separators, and Cyrillic `ё`/`й` stay distinct.
fn fold_fts5_unicode61(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch.to_ascii_lowercase());
            continue;
        }
        if is_fts5_unicode61_diacritic(ch) {
            continue;
        }
        let mut decomposed = ['\0'; 4];
        let mut len = 0usize;
        unicode_normalization::char::decompose_canonical(ch, |part| {
            if len < decomposed.len() {
                decomposed[len] = part;
            }
            len += 1;
        });
        if len == 2
            && decomposed[0].is_ascii_alphabetic()
            && is_fts5_unicode61_diacritic(decomposed[1])
        {
            out.push(decomposed[0].to_ascii_lowercase());
        } else {
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    out
}

/// Split folded `text` into word runs of letters and digits (underscores and any combining marks
/// not removed by [`fold_fts5_unicode61`] separate words, as in SQLite FTS5 `unicode61`).
fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !c.is_alphanumeric() || unicode_normalization::char::is_combining_mark(c))
        .filter(|word| !word.is_empty())
        .collect()
}

/// How many times `phrase` occurs in `haystack` as adjacent whole words (including overlaps),
/// in O(haystack.len() + phrase.len()) time.
fn phrase_occurrences(haystack: &[&str], phrase: &[&str]) -> usize {
    match phrase {
        [] => return 0,
        [word] => return haystack.iter().filter(|&&w| w == *word).count(),
        _ => {}
    }
    if haystack.len() < phrase.len() {
        return 0;
    }

    let mut lps = vec![0usize; phrase.len()];
    let mut matched = 0usize;
    for i in 1..phrase.len() {
        while matched > 0 && phrase[i] != phrase[matched] {
            matched = lps[matched - 1];
        }
        if phrase[i] == phrase[matched] {
            matched += 1;
            lps[i] = matched;
        }
    }

    let mut count = 0usize;
    let mut j = 0usize;
    for &word in haystack {
        while j > 0 && word != phrase[j] {
            j = lps[j - 1];
        }
        if word == phrase[j] {
            j += 1;
            if j == phrase.len() {
                count += 1;
                j = lps[j - 1];
            }
        }
    }
    count
}

/// Score a document held in memory.
///
/// Matches whole words like the FTS5 index the same document sits in once it is persisted.
/// Matching substrings instead would make a query's answer depend on whether the file was edited
/// since the last full build.
pub(crate) fn lexical_score(document: &IndexedDocument, query: &str) -> Option<f32> {
    let terms = query_terms(query);
    if terms.is_empty() {
        return None;
    }

    // A symbol whose name is exactly the whole query is the strongest possible lexical signal.
    let symbol = fold_fts5_unicode61(&document.symbol_name);
    if symbol == fold_fts5_unicode61(query.trim()) {
        return Some(1.0);
    }

    let text = fold_fts5_unicode61(&document.text);
    let symbol = words(&symbol);
    let text = words(&text);

    // OR semantics: any matched term surfaces the document. The strongest single-term match sets
    // the base score and each additional matched term adds a small breadth bonus, so a chunk that
    // matches more of the query ranks above one that matches fewer without letting a single exact
    // identifier match be buried by unrelated natural-language words.
    let mut best = 0.0f32;
    let mut matched = 0usize;
    for term in &terms {
        let term = fold_fts5_unicode61(term);
        let phrase = words(&term);
        let term_score = if phrase_occurrences(&symbol, &phrase) > 0 {
            0.95
        } else {
            match phrase_occurrences(&text, &phrase) {
                0 => 0.0,
                occurrences => (0.70 + occurrences.min(10) as f32 * 0.02).min(0.90),
            }
        };
        if term_score > 0.0 {
            matched += 1;
            best = best.max(term_score);
        }
    }

    if matched == 0 {
        return None;
    }
    let breadth_bonus = 0.005 * (matched - 1) as f32;
    Some((best + breadth_bonus).min(1.0))
}

/// Corpus statistics of a lexical index for a specific query: total rows, total tokens across
/// indexed columns, and per-term document frequencies.
pub(crate) struct CorpusStats {
    rows: u64,
    tokens: u64,
    /// Pre-split lowercased phrases of each query term with their document frequency (`holders`).
    terms: Vec<(Vec<String>, u64)>,
}

impl CorpusStats {
    pub(crate) fn new(rows: u64, tokens: u64, terms: Vec<(&str, u64)>) -> Self {
        let terms = terms
            .into_iter()
            .map(|(term, holders)| {
                let folded = fold_fts5_unicode61(term);
                let phrase = words(&folded).into_iter().map(str::to_owned).collect();
                (phrase, holders)
            })
            .collect();
        Self { rows, tokens, terms }
    }

    /// Subtracts one persisted document hidden by the workspace overlay from the corpus totals.
    pub(crate) fn subtract_document(&mut self, symbol_name: &str, text: &str) {
        let (tokens, matched_terms) = self.measure_document(symbol_name, text);
        self.rows = self.rows.saturating_sub(1);
        self.tokens = self.tokens.saturating_sub(tokens);
        for ((_, total), matched) in self.terms.iter_mut().zip(matched_terms) {
            if matched {
                *total = total.saturating_sub(1);
            }
        }
    }

    /// Adds in-memory overlay documents into the corpus statistics.
    pub(crate) fn add_documents<'a>(
        &mut self,
        documents: impl Iterator<Item = &'a IndexedDocument>,
    ) {
        for doc in documents {
            let (tokens, matched_terms) = self.measure_document(&doc.symbol_name, &doc.text);
            self.rows = self.rows.saturating_add(1);
            self.tokens = self.tokens.saturating_add(tokens);
            for ((_, total), matched) in self.terms.iter_mut().zip(matched_terms) {
                if matched {
                    *total = total.saturating_add(1);
                }
            }
        }
    }

    fn measure_document(&self, symbol_name: &str, text: &str) -> (u64, Vec<bool>) {
        let symbol = fold_fts5_unicode61(symbol_name);
        let text = fold_fts5_unicode61(text);
        let (symbol_words, text_words) = (words(&symbol), words(&text));
        let tokens = (symbol_words.len() + text_words.len()) as u64;
        let matched = self
            .terms
            .iter()
            .map(|(phrase, _)| {
                let phrase: Vec<&str> = phrase.iter().map(String::as_str).collect();
                phrase_occurrences(&symbol_words, &phrase) > 0
                    || phrase_occurrences(&text_words, &phrase) > 0
            })
            .collect();
        (tokens, matched)
    }
}

/// The `bm25` of FTS5 for documents held in memory, over the statistics of the visible corpus.
/// Only ranks of one formula over one corpus can be sorted together: on any other scale a
/// document changes its place because it was edited, whatever the edit was.
pub(crate) struct Bm25 {
    /// Pre-split folded query term phrases with their inverse document frequency.
    terms: Vec<(Vec<String>, f64)>,
    average_length: f64,
}

impl Bm25 {
    pub(crate) fn empty() -> Self {
        Self { terms: Vec::new(), average_length: 1.0 }
    }

    pub(crate) fn from_corpus_stats(stats: CorpusStats) -> Self {
        let rows = stats.rows as f64;
        let rarity = |holders: u64| {
            let holders = holders as f64;
            let idf = ((rows - holders + 0.5) / (holders + 0.5)).ln();
            // FTS5 floors the weight of a term found in half of the rows or more.
            if idf > 0.0 {
                idf
            } else {
                1e-6
            }
        };
        let average_length =
            if stats.tokens > 0 { stats.tokens as f64 / stats.rows.max(1) as f64 } else { 1.0 };
        Self {
            terms: stats
                .terms
                .into_iter()
                .map(|(phrase, holders)| (phrase, rarity(holders)))
                .collect(),
            average_length,
        }
    }

    /// The `rank` FTS5 would give the document: negative, smaller is better. `None` when the
    /// document contains no term of the query.
    pub(crate) fn rank(&self, document: &IndexedDocument) -> Option<f64> {
        self.rank_fields(&document.symbol_name, &document.text)
    }

    pub(crate) fn rank_fields(&self, symbol_name: &str, text: &str) -> Option<f64> {
        const K1: f64 = 1.2;
        const B: f64 = 0.75;
        let symbol = fold_fts5_unicode61(symbol_name);
        let text = fold_fts5_unicode61(text);
        let (symbol, text) = (words(&symbol), words(&text));
        let length = (symbol.len() + text.len()) as f64;
        let saturation = K1 * (1.0 - B + B * length / self.average_length);
        let relevance: f64 = self
            .terms
            .iter()
            .map(|(phrase, idf)| {
                let phrase: Vec<&str> = phrase.iter().map(String::as_str).collect();
                let found =
                    phrase_occurrences(&symbol, &phrase) + phrase_occurrences(&text, &phrase);
                idf * ((found as f64 * (K1 + 1.0)) / (found as f64 + saturation))
            })
            .sum();
        (relevance > 0.0).then_some(-relevance)
    }

    /// The `limit` best of `documents` with their ranks, the best first (with deterministic
    /// tie-breaking matching `Store::text_search`).
    pub(crate) fn hits<'a>(
        &self,
        documents: impl Iterator<Item = &'a IndexedDocument>,
        limit: usize,
    ) -> Vec<(f64, SearchHit)> {
        let mut ranked: Vec<_> =
            documents.filter_map(|document| Some((self.rank(document)?, document))).collect();
        ranked.sort_by(|lhs, rhs| {
            lhs.0
                .total_cmp(&rhs.0)
                .then_with(|| lhs.1.root_id.cmp(&rhs.1.root_id))
                .then_with(|| lhs.1.path.cmp(&rhs.1.path))
                .then_with(|| lhs.1.line_start.cmp(&rhs.1.line_start))
                .then_with(|| lhs.1.symbol_name.cmp(&rhs.1.symbol_name))
        });
        ranked
            .into_iter()
            .take(limit)
            .map(|(rank, document)| (rank, SearchHit::from_document(document, rank_score(rank))))
            .collect()
    }
}

/// Deterministic order for merged persisted and overlay BM25 hits: smaller `rank` first, breaking
/// ties by `(root_id, file_path, line_start, symbol_name)` so moving a file into the overlay never
/// flips equal-rank results.
pub(crate) fn cmp_ranked_hits(
    lhs: &(f64, SearchHit),
    rhs: &(f64, SearchHit),
) -> std::cmp::Ordering {
    lhs.0
        .total_cmp(&rhs.0)
        .then_with(|| lhs.1.root_id.cmp(&rhs.1.root_id))
        .then_with(|| lhs.1.file_path.cmp(&rhs.1.file_path))
        .then_with(|| lhs.1.line_start.cmp(&rhs.1.line_start))
        .then_with(|| lhs.1.symbol_name.cmp(&rhs.1.symbol_name))
}

/// FTS5 `rank` is negative and *smaller is better*. Map it to a [0,1) score that *increases*
/// with relevance, so that a consumer sorting by the score keeps the strongest match first.
pub(crate) fn rank_score(rank: f64) -> f32 {
    1.0 - 1.0 / (1.0 - rank as f32)
}

/// Whether a chunk's symbol metadata represents the declaration (part 1) of `symbol_name`.
pub fn is_exact_symbol_definition(
    symbol_name: &str,
    source_span: Option<&crate::SourceSpan>,
    target: &str,
) -> bool {
    match source_span {
        Some(span) => {
            span.part_index == 1 && stdx::unicode::eq_ignore_case_nfc(&span.parent_symbol, target)
        }
        None => {
            let trimmed = symbol_name.trim();
            stdx::unicode::eq_ignore_case_nfc(trimmed, target)
                || trimmed
                    .strip_suffix(" (часть 1)")
                    .is_some_and(|base| stdx::unicode::eq_ignore_case_nfc(base, target))
        }
    }
}

/// Find exact `code` method definitions matching `symbol_name` (case-insensitively) in files
/// accepted by `path_matches`, merging persisted store chunks and any active workspace overlay.
pub(crate) fn find_code_symbol_definitions(
    store: &crate::Store,
    overlay: Option<&crate::workspace_overlay::WorkspaceOverlayIndex>,
    symbol_name: &str,
    path_matches: impl Fn(&str) -> bool,
) -> Result<Vec<SearchHit>, crate::SearchError> {
    let mut hits = Vec::new();
    let matched_ids: Vec<i64> = store
        .find_code_chunks_by_symbol(symbol_name)?
        .into_iter()
        .filter_map(|(id, path)| path_matches(&path).then_some(id))
        .collect();
    if !matched_ids.is_empty() {
        let infos = store.chunks_by_ids(&matched_ids)?;
        for id in matched_ids {
            let Some(info) = infos.get(&id) else { continue };
            if info.collection != "code"
                || !path_matches(&info.file_path)
                || !is_exact_symbol_definition(
                    &info.symbol_name,
                    info.source_span.as_ref(),
                    symbol_name,
                )
            {
                continue;
            }
            if overlay.is_some_and(|ov| {
                ov.hidden_paths.contains(&crate::FileKey::new(&info.root_id, &info.file_path))
            }) {
                continue;
            }
            hits.push(SearchHit {
                collection: info.collection.clone(),
                root_id: info.root_id.clone(),
                file_path: info.file_path.clone(),
                symbol_name: info.symbol_name.clone(),
                kind: info.kind.clone(),
                text: info.text.clone(),
                line_start: info.line_start,
                line_end: info.line_end,
                score: 1.0,
                source_span: info.source_span.clone(),
            });
        }
    }
    if let Some(overlay) = overlay {
        hits.extend(overlay_code_symbol_definitions(overlay, symbol_name, &path_matches));
    }
    hits.sort_by(|a, b| {
        (a.root_id.as_str(), a.file_path.as_str(), a.line_start).cmp(&(
            b.root_id.as_str(),
            b.file_path.as_str(),
            b.line_start,
        ))
    });
    Ok(hits)
}

pub(crate) fn overlay_code_symbol_definitions(
    overlay: &crate::workspace_overlay::WorkspaceOverlayIndex,
    symbol_name: &str,
    path_matches: impl Fn(&str) -> bool,
) -> Vec<SearchHit> {
    overlay
        .lexical_documents
        .iter()
        .filter(|doc| {
            doc.collection == "code"
                && path_matches(&doc.path)
                && is_exact_symbol_definition(
                    &doc.symbol_name,
                    doc.source_span.as_ref(),
                    symbol_name,
                )
        })
        .map(|doc| SearchHit {
            collection: doc.collection.clone(),
            root_id: doc.root_id.clone(),
            file_path: doc.path.clone(),
            symbol_name: doc.symbol_name.clone(),
            kind: doc.kind.clone(),
            text: doc.text.clone(),
            line_start: doc.line_start,
            line_end: doc.line_end,
            score: 1.0,
            source_span: doc.source_span.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        find_code_symbol_definitions, fts5_match_query, is_exact_symbol_definition,
        lexical_hits_for_documents, query_terms,
    };
    use crate::IndexedDocument;

    fn doc(path: &str, symbol_name: &str, text: &str) -> IndexedDocument {
        IndexedDocument {
            collection: "code".to_owned(),
            root_id: crate::CONFIGURATION_ROOT_ID.to_owned(),
            path: path.to_owned(),
            symbol_name: symbol_name.to_owned(),
            kind: "procedure".to_owned(),
            line_start: 1,
            line_end: 2,
            text: text.to_owned(),
            content_hash: format!("hash-{symbol_name}"),
            graph_context: None,
            source_span: None,
        }
    }

    #[test]
    fn exact_symbol_match_ranks_above_body_match() {
        let documents = [
            doc("A.bsl", "Найти", "Текст без совпадения"),
            doc("B.bsl", "Другая", "Вызов Найти в теле"),
        ];

        let hits = lexical_hits_for_documents(documents.iter(), "Найти", 10);

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].symbol_name, "Найти");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn query_terms_splits_words_and_drops_punctuation_only_tokens() {
        assert_eq!(query_terms("ВызватьHTTPМетод отправка"), vec!["ВызватьHTTPМетод", "отправка"]);
        // A punctuation-only fragment carries no token and must be dropped.
        assert_eq!(query_terms("Найти ()"), vec!["Найти"]);
        assert!(query_terms("   ").is_empty());
        assert!(query_terms("--").is_empty());
        // Case-insensitive duplicates collapse to the first spelling.
        assert_eq!(query_terms("Найти найти НАЙТИ Прочее"), vec!["Найти", "Прочее"]);
    }

    #[test]
    fn fts5_match_query_keeps_dotted_identifier_as_one_quoted_token() {
        // A dotted call term stays a single quoted FTS5 token; unicode61 splits the `.`/`()` so it
        // becomes an adjacency phrase over its sub-tokens, which still matches the same dotted call
        // in code. It is intentionally NOT split into independent OR arms.
        assert_eq!(
            fts5_match_query("КоннекторHTTP.ВызватьМетод()"),
            Some("\"КоннекторHTTP.ВызватьМетод()\"".to_owned())
        );
    }

    #[test]
    fn fts5_match_query_or_joins_quoted_terms() {
        assert_eq!(
            fts5_match_query("ВызватьHTTPМетод отправка"),
            Some("\"ВызватьHTTPМетод\" OR \"отправка\"".to_owned())
        );
        // Internal double-quotes are doubled so they cannot escape the quoted token.
        assert_eq!(fts5_match_query("a\"b"), Some("\"a\"\"b\"".to_owned()));
        assert_eq!(fts5_match_query("   "), None);
    }

    #[test]
    fn multi_term_query_surfaces_any_term_and_breadth_wins() {
        // `both` contains both query terms; `one` contains only the identifier. With OR semantics
        // both surface (the old whole-phrase match found neither), and the broader match ranks
        // first.
        let documents = [
            doc("one.bsl", "Прочее", "вызов ВызватьHTTПМетод тут"),
            doc("both.bsl", "Прочее", "ВызватьHTTПМетод выполняет отправку запроса"),
        ];

        let hits = lexical_hits_for_documents(documents.iter(), "ВызватьHTTПМетод отправку", 10);

        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].file_path, "both.bsl");
        assert!(hits[0].score > hits[1].score);
    }

    #[test]
    fn exact_symbol_definition_rejects_part_two_without_source_span() {
        assert!(is_exact_symbol_definition("Метод", None, "метод"));
        assert!(is_exact_symbol_definition("Метод (часть 1)", None, "Метод"));
        assert!(!is_exact_symbol_definition("Метод (часть 2)", None, "Метод"));
        assert!(is_exact_symbol_definition("Раи\u{306}он", None, "Район"));
    }

    #[test]
    fn find_code_symbol_definitions_rechecks_path_after_concurrent_rowid_reuse() {
        let dir = stdx::test_temp::tempdir().unwrap();
        let db_path = dir.path().join("s.db");
        let mut writer = crate::Store::open(&db_path).unwrap();
        let chunk = crate::Chunk {
            kind: crate::ChunkKind::Procedure,
            name: "Run".to_owned(),
            is_export: true,
            annotations: Vec::new(),
            line_start: 1,
            line_end: 3,
            text: "Procedure Run() Export\nEndProcedure".to_owned(),
        };
        let path_a = "CommonModules/A/Ext/Module.bsl";
        let path_b = "CommonModules/B/Ext/Module.bsl";
        writer.reindex_file("", path_a, &[1; 32], std::slice::from_ref(&chunk), None).unwrap();

        let reader = crate::Store::open_reader(&db_path).unwrap();
        let writer = std::cell::RefCell::new(writer);
        let hits = find_code_symbol_definitions(&reader, None, "Run", |path| {
            if path != path_a {
                return false;
            }
            let mut w = writer.borrow_mut();
            w.remove_file("", path_a, "code").unwrap();
            w.reindex_file("", path_b, &[2; 32], std::slice::from_ref(&chunk), None).unwrap();
            true
        })
        .unwrap();

        assert!(hits.iter().all(|h| h.file_path == path_a), "unexpected hits: {hits:?}");
    }

    /// An edit that has nothing to do with the query changes neither the answer of the running
    /// engine nor its agreement with an engine that indexes the edited file from scratch.
    #[test]
    fn an_unrelated_edit_keeps_the_answer() {
        const QUERIES: [(&str, usize); 5] =
            [("Цена", 0), ("Продажи", 0), ("ЦенаПродажи", 1), ("Расчёт", 1), ("Общий.Округ", 0)];
        let answers = |engine: &crate::SearchEngine| {
            QUERIES.map(|(query, _)| {
                let hits = engine.text_search(query, 10, Some("code")).unwrap();
                (query, hits.len())
            })
        };

        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let module = workspace.join("Обмен.bsl");
        let source = |added: &str| {
            format!(
                "Процедура ЦенаПродажи() Экспорт\n\tРасчёт_Итога = Общий.Округлить(1);\n{added}КонецПроцедуры\n"
            )
        };
        std::fs::write(&module, source("")).unwrap();
        let mut engine = crate::SearchEngine::fts_only(&workspace.join("running.db")).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.prime_workspace_overlay().unwrap();
        assert_eq!(answers(&engine), QUERIES, "before the edit");

        std::fs::write(&module, source("\tА = 1;\n")).unwrap();
        assert!(engine.mark_workspace_path_dirty(&module).unwrap());
        assert_eq!(answers(&engine), QUERIES, "after the edit");
        assert_eq!(
            engine.workspace_overlay_stats().unwrap().unwrap().overlay_files,
            1,
            "the edited file must answer from memory, or the comparison proves nothing"
        );

        let mut fresh = crate::SearchEngine::fts_only(&workspace.join("fresh.db")).unwrap();
        fresh.index_directory_fts(workspace).unwrap();
        assert_eq!(answers(&fresh), QUERIES, "indexed from scratch");
    }

    /// An edited file keeps its place among the matches: the list is the one an engine started
    /// from scratch on the same files gives.
    #[test]
    fn an_edited_file_keeps_its_place_among_the_matches() {
        let order = |engine: &crate::SearchEngine, query: &str, limit: usize| {
            let hits = engine.text_search(query, limit, Some("code")).unwrap();
            hits.into_iter().map(|hit| hit.symbol_name).collect::<Vec<_>>()
        };
        let dir = stdx::test_temp::tempdir().unwrap();
        let workspace = dir.path();
        let module = |name: &str, body: &str| {
            let text = format!("Процедура {name}()\n{body}КонецПроцедуры\n");
            std::fs::write(workspace.join(format!("{name}.bsl")), text).unwrap();
        };
        let long = format!("\tА = Остаток;\n{}\tБ = Остаток;\n", "\tИтог = 0;\n".repeat(60));
        module("Короткий", "\tА = Остаток;\n");
        module("Средний", "\tА = Остаток;\n\tБ = Остаток;\n");
        module("Длинный", &long);
        let mut engine = crate::SearchEngine::fts_only(&workspace.join("running.db")).unwrap();
        engine.index_directory_fts(workspace).unwrap();
        engine.set_workspace_root(workspace);
        engine.enable_workspace_watcher_mode();
        engine.prime_workspace_overlay().unwrap();
        let before = order(&engine, "Остаток", 10);
        assert_eq!(before, ["Средний", "Короткий", "Длинный"]);

        module("Длинный", &format!("{long}\t// проверка\n"));
        assert!(engine.mark_workspace_path_dirty(workspace.join("Длинный.bsl")).unwrap());
        assert_eq!(order(&engine, "Остаток", 10), before, "after the edit");
        assert_eq!(order(&engine, "Остаток", 2), before[..2], "the limit drops the same match");
        assert_eq!(engine.workspace_overlay_stats().unwrap().unwrap().overlay_files, 1);

        let mut fresh = crate::SearchEngine::fts_only(&workspace.join("fresh.db")).unwrap();
        fresh.index_directory_fts(workspace).unwrap();
        for query in [
            "Остаток",
            "Остаток Средний",
            "Длинный",
            "Итог Остаток",
            "проверка",
            "проверка Средний",
        ] {
            assert_eq!(order(&engine, query, 10), order(&fresh, query, 10), "{query}");
        }
        assert_eq!(
            order(&engine, "проверка Средний", 1),
            order(&fresh, "проверка Средний", 1),
            "new word added by edit must not inflate its IDF over persisted matches"
        );
    }

    #[test]
    fn visible_corpus_and_equal_rank_ties_match_fresh_index() {
        let order = |engine: &crate::SearchEngine, query: &str, limit: usize| {
            let hits = engine.text_search(query, limit, Some("code")).unwrap();
            hits.into_iter().map(|hit| hit.symbol_name).collect::<Vec<_>>()
        };

        // Case 1: editing a file changes avgdl enough to flip order unless visible corpus stats
        // reflect the replacement.
        let dir = stdx::test_temp::tempdir().unwrap();
        let ws = dir.path();
        let write = |name: &str, body: &str| {
            std::fs::write(
                ws.join(format!("{name}.bsl")),
                format!("Процедура {name}()\n{body}КонецПроцедуры\n"),
            )
            .unwrap();
        };
        write("Alpha", "\tx = Needle;\n");
        write("Beta", "\tx = Needle; y = 0;\n");
        let mut engine = crate::SearchEngine::fts_only(&ws.join("running.db")).unwrap();
        engine.index_directory_fts(ws).unwrap();
        engine.set_workspace_root(ws);
        engine.enable_workspace_watcher_mode();
        engine.prime_workspace_overlay().unwrap();

        write("Alpha", "\tx = Needle; y = Needle; z = 0; z = 0; z = 0; z = 0; z = 0; z = 0;\n");
        assert!(engine.mark_workspace_path_dirty(ws.join("Alpha.bsl")).unwrap());
        let mut fresh = crate::SearchEngine::fts_only(&ws.join("fresh.db")).unwrap();
        fresh.index_directory_fts(ws).unwrap();
        assert_eq!(order(&engine, "Needle", 1), order(&fresh, "Needle", 1));

        // Case 2: equal-rank procedures keep their order when the first one moves to overlay.
        let dir2 = stdx::test_temp::tempdir().unwrap();
        let ws2 = dir2.path();
        let write2 = |name: &str, body: &str| {
            std::fs::write(
                ws2.join(format!("{name}.bsl")),
                format!("Процедура {name}()\n{body}КонецПроцедуры\n"),
            )
            .unwrap();
        };
        write2("Alpha", "\tx = Needle;\n");
        write2("Beta", "\tx = Needle;\n");
        let mut eq_engine = crate::SearchEngine::fts_only(&ws2.join("running.db")).unwrap();
        eq_engine.index_directory_fts(ws2).unwrap();
        eq_engine.set_workspace_root(ws2);
        eq_engine.enable_workspace_watcher_mode();
        eq_engine.prime_workspace_overlay().unwrap();
        let before = order(&eq_engine, "Needle", 2);
        write2(&before[0], "\tother = Needle;\n");
        assert!(eq_engine
            .mark_workspace_path_dirty(ws2.join(format!("{}.bsl", before[0])))
            .unwrap());
        assert_eq!(order(&eq_engine, "Needle", 1), before[..1]);

        // Case 3: overlay-only search on an empty persisted index computes exact avgdl from
        // overlay docs (both order and scores match a freshly built index, and 0 < tokens < rows
        // is not clamped to 1.0).
        let dir3 = stdx::test_temp::tempdir().unwrap();
        let ws3 = dir3.path();
        std::fs::write(ws3.join("А.bsl"), "Остаток").unwrap();
        std::fs::write(ws3.join("Б.bsl"), "Процедура Остаток()\n\tОстаток = 1;\nКонецПроцедуры\n")
            .unwrap();
        std::fs::write(
            ws3.join("В.bsl"),
            format!("Процедура В()\n{}КонецПроцедуры\n", "\tСообщить(1);\n".repeat(50)),
        )
        .unwrap();
        let mut empty_idx = crate::SearchEngine::fts_only(&ws3.join("empty.db")).unwrap();
        empty_idx.set_workspace_root(ws3);
        empty_idx.prime_workspace_overlay().unwrap();
        let mut fresh3 = crate::SearchEngine::fts_only(&ws3.join("fresh.db")).unwrap();
        fresh3.index_directory_fts(ws3).unwrap();
        let empty_hits = empty_idx.text_search("Остаток", 10, Some("code")).unwrap();
        let fresh_hits = fresh3.text_search("Остаток", 10, Some("code")).unwrap();
        assert_eq!(
            empty_hits.iter().map(|h| &h.file_path).collect::<Vec<_>>(),
            fresh_hits.iter().map(|h| &h.file_path).collect::<Vec<_>>()
        );
        for (lhs, rhs) in empty_hits.iter().zip(fresh_hits.iter()) {
            assert!(rhs.score > 0.0);
            assert!(
                (lhs.score - rhs.score).abs() <= rhs.score.abs() * 1e-5,
                "empty index score {} != fresh score {} for {}",
                lhs.score,
                rhs.score,
                lhs.file_path
            );
        }
        // A huge requested limit on a non-matching query must not over-allocate or panic.
        assert!(empty_idx
            .text_search("НетТакогоСлова", (isize::MAX as usize) / 4, Some("code"))
            .unwrap()
            .is_empty());
        // Explicitly verify average_length < 1.0 (0 < tokens < rows) is not clamped to 1.0.
        let sub_unit =
            super::Bm25::from_corpus_stats(super::CorpusStats::new(4, 2, vec![("needle", 1)]));
        let clamped =
            super::Bm25::from_corpus_stats(super::CorpusStats::new(4, 4, vec![("needle", 1)]));
        assert!(
            sub_unit.rank_fields("", "needle").unwrap()
                > clamped.rank_fields("", "needle").unwrap(),
            "sub-unit average_length (0.5) must penalize length-1 doc more than average_length 1.0"
        );

        // Case 4: lengthening an unrelated file shifts avgdl so persisted D rises from #4 to #1
        // even for limit=1 (must not be dropped by an old-rank shortlist).
        let dir4 = stdx::test_temp::tempdir().unwrap();
        let ws4 = dir4.path();
        let write4 = |name: &str, body: &str| {
            std::fs::write(
                ws4.join(format!("{name}.bsl")),
                format!("Процедура {name}()\n{body}КонецПроцедуры\n"),
            )
            .unwrap();
        };
        for name in ["A", "B", "C"] {
            write4(name, "\tx = Needle;\n");
        }
        write4("D", "\tx = Needle; y = Needle; z = 0; z = 0; z = 0; z = 0;\n");
        write4("E", "\tx = 0;\n");
        let mut engine4 = crate::SearchEngine::fts_only(&ws4.join("running.db")).unwrap();
        engine4.index_directory_fts(ws4).unwrap();
        engine4.set_workspace_root(ws4);
        engine4.enable_workspace_watcher_mode();
        engine4.prime_workspace_overlay().unwrap();
        write4("E", &"\tx = 0;\n".repeat(50));
        assert!(engine4.mark_workspace_path_dirty(ws4.join("E.bsl")).unwrap());
        let mut fresh4 = crate::SearchEngine::fts_only(&ws4.join("fresh.db")).unwrap();
        fresh4.index_directory_fts(ws4).unwrap();
        assert_eq!(order(&engine4, "Needle", 1), ["D"]);
        assert_eq!(order(&engine4, "Needle", 1), order(&engine4, "Needle", 2)[..1]);
        assert_eq!(order(&engine4, "Needle", 1), order(&fresh4, "Needle", 1));

        // Case 5: Latin diacritics on persisted chunks preserve unicode61 matching during overlay
        // re-ranking.
        let dir5 = stdx::test_temp::tempdir().unwrap();
        let ws5 = dir5.path();
        let write5 = |name: &str, body: &str| {
            std::fs::write(
                ws5.join(format!("{name}.bsl")),
                format!("Процедура {name}()\n{body}КонецПроцедуры\n"),
            )
            .unwrap();
        };
        write5("A", "\tx = \"Café Target\";\n");
        write5("B", "\tx = \"Cafe Target Extra\";\n");
        write5("C", "\tx = 0;\n");
        let mut engine5 = crate::SearchEngine::fts_only(&ws5.join("running.db")).unwrap();
        engine5.index_directory_fts(ws5).unwrap();
        engine5.set_workspace_root(ws5);
        engine5.enable_workspace_watcher_mode();
        engine5.prime_workspace_overlay().unwrap();
        assert_eq!(order(&engine5, "Cafe Target", 2), ["A", "B"]);
        write5("C", "\tx = 11;\n");
        assert!(engine5.mark_workspace_path_dirty(ws5.join("C.bsl")).unwrap());
        assert_eq!(order(&engine5, "Cafe Target", 2), ["A", "B"]);

        // Case 6: editing a file to empty/comments leaves lexical_documents empty while hiding its
        // old chunks; visible-corpus stats must still subtract the hidden file.
        let dir6 = stdx::test_temp::tempdir().unwrap();
        let ws6 = dir6.path();
        let write6 = |name: &str, body: &str| {
            std::fs::write(
                ws6.join(format!("{name}.bsl")),
                format!("Процедура {name}()\n{body}КонецПроцедуры\n"),
            )
            .unwrap();
        };
        write6("Alpha", &format!("\tx = Needle;\n{}", "\ty = 0;\n".repeat(60)));
        write6("Beta", "\tx = Needle;\n");
        write6("Gamma", "\tx = Needle; y = Needle; z = 0; z = 0;\n");
        let mut engine6 = crate::SearchEngine::fts_only(&ws6.join("running.db")).unwrap();
        engine6.index_directory_fts(ws6).unwrap();
        engine6.set_workspace_root(ws6);
        engine6.enable_workspace_watcher_mode();
        engine6.prime_workspace_overlay().unwrap();
        std::fs::write(ws6.join("Alpha.bsl"), "// комментарий\n").unwrap();
        assert!(engine6.mark_workspace_path_dirty(ws6.join("Alpha.bsl")).unwrap());
        let mut fresh6 = crate::SearchEngine::fts_only(&ws6.join("fresh.db")).unwrap();
        fresh6.index_directory_fts(ws6).unwrap();
        let hits6 = engine6.text_search("Needle", 10, Some("code")).unwrap();
        let fresh_hits6 = fresh6.text_search("Needle", 10, Some("code")).unwrap();
        assert_eq!(
            hits6.iter().map(|h| &h.symbol_name).collect::<Vec<_>>(),
            fresh_hits6.iter().map(|h| &h.symbol_name).collect::<Vec<_>>()
        );
        for (lhs, rhs) in hits6.iter().zip(fresh_hits6.iter()) {
            assert!(rhs.score > 0.0);
            assert!(
                (lhs.score - rhs.score).abs() <= rhs.score.abs() * 1e-5,
                "emptied-file score {} != fresh score {} for {}",
                lhs.score,
                rhs.score,
                lhs.symbol_name
            );
        }
    }

    /// Every query answers the same from memory and from the FTS5 table the documents are
    /// persisted in.
    #[test]
    fn in_memory_matching_agrees_with_fts5() {
        let documents = [
            doc("whole.bsl", "Альфа", "А = Общий.Гамма(1);"),
            doc("part.bsl", "Бета", "А = РасшОбщий.Гамма(1);"),
            doc("part_of_name.bsl", "ОбщийСклад", "Возврат;"),
            doc("underscore.bsl", "Расш_Общий", "Возврат;"),
            doc("upper.bsl", "Дельта", "ОБЩИЙ.ГАММА();"),
            doc("apart.bsl", "Эта", "Общий = 1; Гамма();"),
            doc("diacritic.bsl", "Кафе", "Текст = \"Café\"; Иначе = \"Ещё\";"),
            doc("nfd.bsl", "КафеНфд", "Текст = \"Cafe\u{0301}\";"),
            doc("arabic.bsl", "Арабский", "ك\u{0650}تاب"),
        ];
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE VIRTUAL TABLE fts USING fts5(symbol_name, text, tokenize='unicode61');",
        )
        .unwrap();
        for (rowid, document) in documents.iter().enumerate() {
            conn.execute(
                "INSERT INTO fts(rowid, symbol_name, text) VALUES (?1, ?2, ?3)",
                rusqlite::params![rowid as i64, document.symbol_name, document.text],
            )
            .unwrap();
        }

        for query in [
            "Общий",
            "общий гамма",
            "Общий.Гамма",
            "Общий.Гамма()",
            "Расш",
            "Гам",
            "Расш_Общий",
            "Cafe",
            "Café",
            "Ещё",
            "Еще",
            "كتاب",
            "تاب",
            "ك",
            "ك\u{0650}تاب",
        ] {
            let mut persisted: Vec<String> = conn
                .prepare("SELECT rowid FROM fts WHERE fts MATCH ?1")
                .unwrap()
                .query_map([fts5_match_query(query).unwrap()], |row| row.get::<_, i64>(0))
                .unwrap()
                .map(|rowid| documents[rowid.unwrap() as usize].path.clone())
                .collect();
            let mut in_memory: Vec<String> =
                lexical_hits_for_documents(documents.iter(), query, 10)
                    .into_iter()
                    .map(|hit| hit.file_path)
                    .collect();
            persisted.sort();
            in_memory.sort();
            assert_eq!(in_memory, persisted, "query {query:?}");
        }
    }

    #[test]
    fn phrase_occurrences_counts_overlaps_and_stays_linear() {
        assert_eq!(super::phrase_occurrences(&["а", "а", "а"], &["а", "а"]), 2);
        assert_eq!(super::phrase_occurrences(&["а", "б", "а", "б", "а"], &["а", "б", "а"]), 2);
        assert_eq!(super::phrase_occurrences(&["а", "б"], &["а", "б", "в"]), 0);
        assert_eq!(super::phrase_occurrences(&["а", "а"], &["а"]), 2);
        assert_eq!(super::phrase_occurrences(&["а"], &[]), 0);

        let haystack = vec!["0"; 16_384];
        let mut phrase = vec!["0"; 8_193];
        phrase[8_192] = "1";
        assert_eq!(super::phrase_occurrences(&haystack, &phrase), 0);
    }
}
