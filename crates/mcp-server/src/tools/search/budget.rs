//! Enforce the final wire budget after mandatory indexing telemetry is attached.
use crate::tools::references::{utf16_len, window_around, PREVIEW_CAP};
use rmcp::{
    model::{CallToolResult, ContentBlock},
    ErrorData as McpError,
};
use serde_json::{json, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

fn bytes(response: &CallToolResult) -> usize {
    response
        .content
        .iter()
        .map(|content| match content {
            ContentBlock::Text(text) => text.text.len(),
            _ => 0,
        })
        .sum::<usize>()
        + response
            .structured_content
            .as_ref()
            .map_or(0, |body| serde_json::to_vec(body).expect("JSON serializes").len())
}

fn mirror(response: &mut CallToolResult) {
    if let Some(body) = &response.structured_content {
        response.content =
            vec![ContentBlock::text(serde_json::to_string(body).expect("JSON serializes"))];
    }
}

fn trim(body: &mut Value, count: usize) {
    body["hits"].as_array_mut().expect("hit envelope").truncate(count);
    body["shown"] = json!(count);
    body["budget_exhausted"] = json!(true);
    let detail = if body["total"] == count {
        "snippet lines cut to fit max_output_tokens"
    } else {
        "hits trimmed to fit max_output_tokens"
    };
    if let Some(completeness) = body.pointer_mut("/freshness/completeness") {
        completeness["status"] = json!("partial");
        if let Some(reasons) = completeness["reasons"].as_array_mut() {
            reasons.retain(|reason| reason["code"] != "output_budget");
            reasons.push(json!({"code":"output_budget", "detail":detail}));
        }
    }
}

/// Cut every overlong line of the hits' snippets to a window around the match. A hit so cut
/// says `snippet_truncated`, since the `…` at a cut can as well be the code's own. The snippets
/// were masked whole, before they reached a hit, so a window cannot part a secret from the
/// marker that hides it.
fn shorten_lines(body: &mut Value, query: &str) {
    let needles = QueryNeedles::new(query);
    let size = |hit: &Value| serde_json::to_vec(hit).expect("JSON serializes").len();
    for hit in body["hits"].as_array_mut().expect("hit envelope") {
        let Some(snippet) = hit["snippet"].as_str() else { continue };
        let lines: Vec<_> = snippet.split('\n').map(|line| shorten(line, &needles)).collect();
        if !lines.iter().any(|line| matches!(line, Cow::Owned(_))) {
            continue;
        }
        let mut cut = hit.clone();
        cut["snippet"] = json!(lines.join("\n"));
        cut["snippet_truncated"] = json!(true);
        // A hit must never grow on its way to fitting, and the flag has a length of its own.
        if size(&cut) < size(hit) {
            *hit = cut;
        }
    }
}

fn shorten<'a>(line: &'a str, needles: &QueryNeedles) -> Cow<'a, str> {
    if utf16_len(line) <= PREVIEW_CAP {
        return line.into();
    }
    let (start, width) = needles.locate(line);
    let window = window_around(line, start, width);
    let mark = |cut| if cut { "…" } else { "" };
    let cut = [mark(window.cut_before), &window.text, mark(window.cut_after)].concat();
    let json_len = |s: &str| serde_json::to_string(s).expect("JSON serializes").len();
    // A mark may outweigh what it stands for, and JSON escapes quotes, backslashes, and controls.
    if json_len(&cut) < json_len(line) {
        cut.into()
    } else {
        line.into()
    }
}

fn fold(text: &str) -> String {
    text.chars().map(stdx::case::fold_case).collect()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn find_bounded(haystack: &str, needle: &str) -> Option<usize> {
    let starts_word = needle.chars().next().is_some_and(is_word_char);
    let ends_word = needle.chars().next_back().is_some_and(is_word_char);
    let mut offset = 0;
    while let Some(rel) = haystack[offset..].find(needle) {
        let at = offset + rel;
        let left_ok =
            !starts_word || haystack[..at].chars().next_back().is_none_or(|c| !is_word_char(c));
        let right_ok = !ends_word
            || haystack[at + needle.len()..].chars().next().is_none_or(|c| !is_word_char(c));
        if left_ok && right_ok {
            return Some(at);
        }
        let step = haystack[at..].chars().next().map_or(1, char::len_utf8);
        offset = at + step;
    }
    None
}

fn utf16_col_at(line: &str, folded: &str, byte_at: usize) -> u32 {
    // Folding maps one character to one, so the count of characters carries over.
    let before = folded[..byte_at].chars().count();
    line.chars().take(before).map(|c| c.len_utf16() as u32).sum()
}

/// Pre-folded query terms reused across every long line of a response so repeated or verbose
/// queries do not re-split or re-scan lines per duplicate token.
struct QueryNeedles {
    whole: String,
    whole_utf16: u32,
    words: HashMap<String, (usize, u32)>,
    fallback: Vec<(String, u32)>,
}

impl QueryNeedles {
    // shortcut: cap substring fallback at 32 unique words; exact token lookup handles all words
    // in one linear pass over the line.
    const SUBSTRING_FALLBACK_CAP: usize = 32;

    fn new(query: &str) -> Self {
        let trimmed = query.trim();
        let whole = fold(trimmed);
        let whole_utf16 = utf16_len(trimmed);
        let mut words = HashMap::new();
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        for raw in query.split(|c: char| !is_word_char(c)).filter(|w| !w.is_empty()) {
            let folded = fold(raw);
            if seen.insert(folded.clone()) {
                let char_len = raw.chars().count();
                let width = utf16_len(raw);
                words.insert(folded.clone(), (char_len, width));
                ordered.push((char_len, folded, width));
            }
        }
        ordered.sort_by_key(|(char_len, _, _)| std::cmp::Reverse(*char_len));
        ordered.truncate(Self::SUBSTRING_FALLBACK_CAP);
        let fallback = ordered.into_iter().map(|(_, word, width)| (word, width)).collect();
        Self { whole, whole_utf16, words, fallback }
    }

    /// Where a line answers the query, as a UTF-16 column and width: preferring a token-bounded
    /// match for the whole query or its longest word, then falling back to a substring match, and
    /// finally the head of the line.
    fn locate(&self, line: &str) -> (u32, u32) {
        if self.whole.is_empty() && self.words.is_empty() {
            return (0, 0);
        }
        let folded = fold(line);
        if !self.whole.is_empty() {
            if let Some(at) = find_bounded(&folded, &self.whole) {
                return (utf16_col_at(line, &folded, at), self.whole_utf16);
            }
        }
        if !self.words.is_empty()
            && !(self.words.len() == 1 && self.words.contains_key(&self.whole))
        {
            let mut best: Option<(usize, usize, u32)> = None;
            let mut tok_start: Option<usize> = None;
            for (idx, ch) in folded.char_indices().chain(std::iter::once((folded.len(), ' '))) {
                if is_word_char(ch) {
                    tok_start.get_or_insert(idx);
                } else if let Some(start) = tok_start.take() {
                    if let Some(&(char_len, width)) = self.words.get(&folded[start..idx]) {
                        if best.is_none_or(|(best_len, _, _)| char_len > best_len) {
                            best = Some((char_len, start, width));
                        }
                    }
                }
            }
            if let Some((_, at, width)) = best {
                return (utf16_col_at(line, &folded, at), width);
            }
        }
        if !self.whole.is_empty() {
            if let Some(at) = folded.find(&self.whole) {
                return (utf16_col_at(line, &folded, at), self.whole_utf16);
            }
        }
        for (word, width) in &self.fallback {
            if word == &self.whole {
                continue;
            }
            if let Some(at) = folded.find(word.as_str()) {
                return (utf16_col_at(line, &folded, at), *width);
            }
        }
        (0, 0)
    }
}

pub(crate) fn finalize_indexed_response(
    mut response: CallToolResult,
    max_output_tokens: usize,
    code_query: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let ceiling = max_output_tokens.saturating_mul(4);
    if bytes(&response) <= ceiling {
        return Ok(response);
    }
    let rendered = response.clone();
    // The JSON mirror retains all semantic fields when the human rendering is too large.
    mirror(&mut response);
    if bytes(&response) <= ceiling {
        return Ok(response);
    }
    let count = response
        .structured_content
        .as_ref()
        .and_then(|body| body.get("hits"))
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    let mut floor = response.clone();
    if count > 0 {
        trim(floor.structured_content.as_mut().expect("hit envelope"), 0);
        mirror(&mut floor);
    } else if bytes(&rendered) < bytes(&floor) {
        // Without hits the rendering is already the mandatory envelope; the mirror may be larger.
        floor = rendered;
    }
    let minimum_bytes = bytes(&floor);
    if minimum_bytes > ceiling {
        return Err(McpError::invalid_params(
            "budget_too_small",
            Some(json!({
                "reason":"budget_too_small", "minimum_output_tokens":minimum_bytes.div_ceil(4)
            })),
        ));
    }
    if count == 0 {
        return Ok(floor);
    }
    // The most hits that fit. With none left the answer is the floor, which does.
    let fitting = |mut answer: CallToolResult| {
        for remaining in (1..=count).rev() {
            trim(answer.structured_content.as_mut().expect("hit envelope"), remaining);
            mirror(&mut answer);
            if bytes(&answer) <= ceiling {
                return (remaining, answer);
            }
        }
        (0, floor.clone())
    };
    let (shown, whole) = fitting(response.clone());
    let Some(query) = code_query else { return Ok(whole) };
    // One line of embedded data can outweigh the whole budget and take its hit along. Lines are
    // cut to bring hits back, never where the same hits fit with their lines whole.
    shorten_lines(response.structured_content.as_mut().expect("hit envelope"), query);
    let (shown_cut, cut) = fitting(response);
    Ok(if shown_cut > shown { cut } else { whole })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(hits: Vec<Value>) -> CallToolResult {
        let body = json!({"hits":hits,"shown":hits.len(),"total":hits.len(),
            "degraded":"provider timeout", "freshness":{"completeness":{"status":"partial",
            "reasons":[{"code":"modality_degraded","detail":"provider timeout"}]}},
            "indexing":{"schema_version":"1","targets":[{"kind":"semantic","state":"ready",
            "phase":null,"progress":null,"pass_id":null,"reason_code":null}]}});
        crate::tools::response::structured_with_text("Пример ".repeat(100), body)
    }
    #[test]
    fn lines_give_way_before_hits_and_only_when_the_answer_does_not_fit() {
        let long = "x".repeat(3_000);
        let full = fixture(vec![
            json!({"rank":1,"snippet":"one"}),
            json!({"rank":2,"snippet":format!("head\n{long}")}),
            json!({"rank":3,"snippet":"three"}),
        ]);
        let roomy = bytes(&full).div_ceil(4);
        let kept = finalize_indexed_response(full.clone(), roomy, Some("")).unwrap();
        assert_eq!(kept.structured_content, full.structured_content, "a fitting answer is whole");

        let limited = finalize_indexed_response(full.clone(), 700, Some("")).unwrap();
        let taken = bytes(&limited);
        assert!(taken <= 2_800);
        let body = limited.structured_content.unwrap();
        assert_eq!((&body["shown"], &body["total"]), (&json!(3), &json!(3)));
        assert_eq!(body["hits"][1]["snippet"], format!("head\n{}…", &long[..200]));
        assert_eq!(body["budget_exhausted"], true);
        let detail = "/freshness/completeness/reasons/1/detail";
        assert_eq!(body.pointer(detail).unwrap(), "snippet lines cut to fit max_output_tokens");
        assert_eq!(body["hits"][1]["snippet_truncated"], true);
        assert!(body["hits"][0].get("snippet_truncated").is_none(), "nothing was cut there");

        // With no line left to cut, the tail goes, as before.
        let limited = finalize_indexed_response(full, (taken - 1) / 4, Some("")).unwrap();
        let body = limited.structured_content.unwrap();
        assert_eq!(body["shown"], 2);
        assert_eq!(body["hits"].as_array().unwrap().len(), 2);
        assert_eq!(body.pointer(detail).unwrap(), "hits trimmed to fit max_output_tokens");
    }

    #[test]
    fn a_line_stays_whole_when_cutting_it_brings_no_hit_back() {
        let hit = |len: usize| json!({"snippet":"x".repeat(len)});
        let mut full = fixture([390].into_iter().chain([190; 9]).map(hit).collect());
        full.content = vec![ContentBlock::text("x".repeat(9_000))];
        let mut eight = full.clone();
        trim(eight.structured_content.as_mut().unwrap(), 8);
        mirror(&mut eight);

        let budget = bytes(&eight).div_ceil(4);
        let kept = finalize_indexed_response(full.clone(), budget, Some("")).unwrap();
        assert_eq!(kept.structured_content, eight.structured_content, "eight hits, all whole");

        // A ninth hit still misses the budget by a little, which cutting the line makes up for.
        let body = finalize_indexed_response(full, budget + 100, Some("")).unwrap();
        let body = body.structured_content.unwrap();
        assert_eq!(
            (&body["shown"], &body["hits"][0]["snippet_truncated"]),
            (&json!(9), &json!(true))
        );
    }

    #[test]
    fn a_hit_says_that_its_lines_were_cut_and_pays_for_saying_so() {
        let hits = |snippet: String| {
            let mut body = json!({"hits":[{"snippet":snippet}]});
            shorten_lines(&mut body, "");
            body["hits"][0].take()
        };
        let own = "…".repeat(200);
        assert_eq!(hits(own.clone()), json!({"snippet":own}), "an ellipsis of the code's own");

        // The mark and the flag take 28 bytes together, so the 28 characters they stand for
        // must stay and the 29th is the first worth cutting.
        let flag = serde_json::to_vec(&json!({"snippet_truncated":true})).unwrap().len() - 1;
        let even = "x".repeat(200 + "…".len() + flag);
        assert_eq!(hits(even.clone()), json!({"snippet":even}));
        let cut = hits(even + "x");
        assert_eq!(cut["snippet"], format!("{}…", "x".repeat(200)));
        assert_eq!(cut["snippet_truncated"], true);
    }

    #[test]
    fn a_line_is_cut_only_when_that_makes_it_shorter() {
        let ascii = |len: usize| "x".repeat(len);
        let empty = QueryNeedles::new("");
        assert_eq!(shorten(&ascii(200), &empty), ascii(200));
        // The mark takes three bytes, so dropping up to three single-byte characters saves none.
        assert_eq!(shorten(&ascii(203), &empty), ascii(203));
        assert_eq!(shorten(&ascii(204), &empty), format!("{}…", ascii(200)));

        // Three quotes occupy 6 bytes in JSON versus 3 for `…`, so shortening saves bytes when
        // another line in the same hit already pays for `snippet_truncated`.
        let x = "x".repeat(200);
        let full = fixture(vec![json!({"snippet": format!("{x}\"\"\"\n{}", "y".repeat(3_000))})]);
        let mut fits = fixture(vec![
            json!({"snippet": format!("{x}…\n{}…", "y".repeat(200)), "snippet_truncated": true}),
        ]);
        trim(fits.structured_content.as_mut().unwrap(), 1);
        mirror(&mut fits);
        let got = finalize_indexed_response(full, bytes(&fits).div_ceil(4), Some("none")).unwrap();
        assert_eq!(got.structured_content.unwrap()["shown"], 1);
    }

    #[test]
    fn the_window_stands_at_the_query_or_at_its_longest_word() {
        let pad = "ж".repeat(1_000);
        let line = format!("Раз {pad} Общая.Картинка {pad} Картинка");
        let shown = |query: &str| shorten(&line, &QueryNeedles::new(query)).into_owned();

        assert!(shown(" общая.картинка ").contains(" Общая.Картинка "), "whole, in any case");
        assert!(shown("Раз Общая").contains(" Общая.Картинка "), "the longest word it holds");
        assert!(shown("Раз Нет").starts_with("Раз ж"), "a word it lacks is passed over");
        assert!(shown("Нет").starts_with("Раз ж"), "without a match the head is shown");
        // Length is counted in characters, whatever each takes in bytes.
        let mixed = format!("Код {pad} Token");
        assert!(shorten(&mixed, &QueryNeedles::new("Token Код")).ends_with(" Token"));
        // An astral character takes two columns, and the match behind many must still be found.
        let astral = format!("{}Картинка{pad}", "𝕏".repeat(1_000));
        assert!(shorten(&astral, &QueryNeedles::new("картинка")).contains("𝕏Картинкаж"));
        // A whole-token match beats an earlier substring inside another identifier.
        let token_line = format!("Возврат Кодировка + \"{}\" + Код;", "A".repeat(1_000));
        assert!(shorten(&token_line, &QueryNeedles::new("Код")).ends_with("+ Код;"));
        // Duplicate query words are deduplicated once rather than rescanning the line per repeat.
        let big_line = format!("{} tag", "a".repeat(262_144));
        let repeated_query = format!("{}tag", "bbbb ".repeat(32_768));
        assert_eq!(QueryNeedles::new(&repeated_query).locate(&big_line), (262_145, 3));
    }

    #[test]
    fn indexing_response_budget() {
        let full = fixture(vec![json!({"text":"данные".repeat(200)}), json!({"text":"end"})]);
        let full_budget = bytes(&full).div_ceil(4);
        let kept = finalize_indexed_response(full.clone(), full_budget, None).unwrap();
        assert_eq!(kept.content, full.content);
        let mut floor = full.clone();
        trim(floor.structured_content.as_mut().unwrap(), 0);
        mirror(&mut floor);
        let minimum = bytes(&floor).div_ceil(4);
        let limited = finalize_indexed_response(full.clone(), minimum, None).unwrap();
        assert!(bytes(&limited) <= 4 * minimum);
        let body = limited.structured_content.unwrap();
        assert_eq!(body["shown"], 0);
        assert!(body.get("indexing").is_some());
        assert_eq!(body["degraded"], "provider timeout");
        assert_eq!(body["freshness"]["completeness"]["reasons"].as_array().unwrap().len(), 2);
        let error = finalize_indexed_response(full, minimum - 1, None).unwrap_err();
        assert_eq!(error.message, "budget_too_small");
        assert_eq!(error.data.unwrap()["minimum_output_tokens"], minimum);
        let mut loading = fixture(vec![]);
        let body = loading.structured_content.as_mut().unwrap().as_object_mut().unwrap();
        body.remove("hits");
        body.remove("shown");
        body.remove("total");
        body.insert("status".to_owned(), json!("loading"));
        // A short human line beside a larger JSON body: mirroring would only grow the
        // response, so the advertised minimum is the response as rendered.
        let mut terse = fixture(vec![]);
        terse.content = vec![ContentBlock::text("No results found.")];
        let exact = bytes(&terse).div_ceil(4);
        assert!(finalize_indexed_response(terse.clone(), exact, None).is_ok());
        let error = finalize_indexed_response(terse, exact - 1, None).unwrap_err();
        assert_eq!(error.data.unwrap()["minimum_output_tokens"], exact);
        for mut empty in [fixture(vec![]), loading] {
            mirror(&mut empty);
            let exact = bytes(&empty).div_ceil(4);
            assert!(finalize_indexed_response(empty.clone(), exact, None).is_ok());
            assert!(finalize_indexed_response(empty, exact - 1, None).is_err());
        }
    }
}
