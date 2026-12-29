use crate::{LexicalHit, SearchError};

use super::{serving_row_key, source_spans_for_serving_rows, PostgresBaselineAdapter};

// Explicit Cyrillic case-folding for SQL `translate(...)` so `lower()` remains
// locale-independent for Russian and CIS 1C identifiers even on `LC_CTYPE=C` clusters.
const SQL_CYRILLIC_UPPER: &str = "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯЄІЇҐЎӘҒҚҢӨҰҮҺ";
const SQL_CYRILLIC_LOWER: &str = "абвгдеёжзийклмнопрстуфхцчшщъыьэюяєіїґўәғқңөұүһ";

fn sql_fold_nfc(expr: &str) -> String {
    format!(
        "lower(translate(normalize({expr}, NFC), '{SQL_CYRILLIC_UPPER}', '{SQL_CYRILLIC_LOWER}'))"
    )
}

pub(super) fn find_code_definitions_baseline(
    adapter: &PostgresBaselineAdapter,
    snapshot_id: &str,
    symbol_name: &str,
    path_segment: &str,
    limit: usize,
) -> Result<Vec<LexicalHit>, SearchError> {
    let symbol_name = symbol_name.trim();
    let Some((mid_like, head_like)) = dir_segment_like_patterns(path_segment) else {
        return Ok(Vec::new());
    };
    if symbol_name.is_empty() {
        return Ok(Vec::new());
    }
    adapter.check_storage_readiness()?;

    let symbol_nfc = stdx::unicode::normalize_nfc(symbol_name).into_owned();
    let part1_nfc = format!("{symbol_nfc} (часть 1)");
    let limit = limit.clamp(1, 256) as i64;

    let mut client = adapter.connect()?;
    let mut tx = client
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::RepeatableRead)
        .read_only(true)
        .start()?;

    let symbol_expr = sql_fold_nfc("btrim(symbol_name)");
    let symbol_param = sql_fold_nfc("$2");
    let part1_param = sql_fold_nfc("$3");
    let path_expr = sql_fold_nfc("replace(path, chr(92), '/')");
    let mid_param = sql_fold_nfc("$4");
    let head_param = sql_fold_nfc("$5");
    let sql = format!(
        "SELECT collection, root_id, path, ordinal, symbol_name, kind, line_start, line_end, \
                text, 1.0::real AS rank \
         FROM {} \
         WHERE snapshot_id = $1 \
           AND collection = 'code' \
           AND lower(kind) <> 'header' \
           AND ({symbol_expr} = {symbol_param} OR {symbol_expr} = {part1_param}) \
           AND ({path_expr} LIKE {mid_param} ESCAPE '!' OR {path_expr} LIKE {head_param} ESCAPE '!') \
         ORDER BY root_id, path, ordinal \
         LIMIT $6",
        adapter.table("serving_lexical")
    );
    let rows =
        tx.query(&sql, &[&snapshot_id, &symbol_nfc, &part1_nfc, &mid_like, &head_like, &limit])?;
    if rows.is_empty() && !adapter.lexical_serving_rows_exist(&mut tx, snapshot_id, Some("code"))? {
        if super::serving_cleanup::is_superseded_serving_pruned_in(&mut tx, adapter, snapshot_id)? {
            return Err(super::serving_cleanup::serving_pruned_error(snapshot_id));
        }
        return Err(SearchError::ExternalBaseline(
            "serving_lexical_unavailable: snapshot has no serving rows for lexical search"
                .to_owned(),
        ));
    }

    let source_spans = source_spans_for_serving_rows(adapter, &mut tx, snapshot_id, &rows)?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let source_span = source_spans.get(&serving_row_key(&row)).cloned();
            let row_symbol: String = row.get("symbol_name");
            if !crate::lexical::is_exact_symbol_definition(
                &row_symbol,
                source_span.as_ref(),
                symbol_name,
            ) {
                return None;
            }
            Some(LexicalHit {
                source_span,
                collection: row.get("collection"),
                root_id: row.get("root_id"),
                path: row.get("path"),
                symbol_name: row_symbol,
                kind: row.get("kind"),
                line_start: row.get::<_, i32>("line_start") as u32,
                line_end: row.get::<_, i32>("line_end") as u32,
                text: row.get("text"),
                rank: row.get::<_, f32>("rank"),
            })
        })
        .collect())
}

fn dir_segment_like_patterns(segment: &str) -> Option<(String, String)> {
    let segment = segment.trim();
    if segment.is_empty() || segment.contains(['/', '\\']) {
        return None;
    }
    let normalized = stdx::unicode::normalize_nfc(segment);
    let escaped = normalized.replace('!', "!!").replace('%', "!%").replace('_', "!_");
    Some((format!("%/{escaped}/%"), format!("{escaped}/%")))
}

#[cfg(test)]
mod tests {
    use super::{dir_segment_like_patterns, SQL_CYRILLIC_LOWER, SQL_CYRILLIC_UPPER};

    #[test]
    fn dir_segment_like_patterns_normalizes_nfc_and_escapes_wildcards() {
        assert_eq!(
            dir_segment_like_patterns("Раи\u{306}он"),
            Some(("%/Район/%".to_owned(), "Район/%".to_owned()))
        );
        assert_eq!(
            dir_segment_like_patterns("A_B%C!D"),
            Some(("%/A!_B!%C!!D/%".to_owned(), "A!_B!%C!!D/%".to_owned()))
        );
        assert_eq!(dir_segment_like_patterns(""), None);
        assert_eq!(dir_segment_like_patterns("A/B"), None);
        assert_eq!(dir_segment_like_patterns("A\\B"), None);
    }

    #[test]
    fn sql_cyrillic_folding_tables_match_unicode_lowercase_one_to_one() {
        let upper: Vec<char> = SQL_CYRILLIC_UPPER.chars().collect();
        let lower: Vec<char> = SQL_CYRILLIC_LOWER.chars().collect();
        assert_eq!(upper.len(), lower.len());
        for (u, l) in upper.into_iter().zip(lower) {
            assert_eq!(u.to_lowercase().to_string(), l.to_string(), "mismatch for {u} -> {l}");
        }
    }
}
