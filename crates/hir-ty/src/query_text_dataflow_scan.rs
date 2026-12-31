//! String-replace and template span-matching helpers for query-text dataflow.

use rustc_hash::FxHashMap;

use crate::query_text_dataflow::{SpanMatchKind, TrackedQuerySpan};

fn overlap_window_bounds(
    hay: &str,
    range_s: usize,
    range_e: usize,
    needle_len: usize,
) -> Option<(usize, usize)> {
    if needle_len == 0 || range_s >= range_e || range_e > hay.len() {
        return None;
    }
    let pad = needle_len.saturating_sub(1);
    let mut win_s = range_s.saturating_sub(pad);
    while win_s < hay.len() && !hay.is_char_boundary(win_s) {
        win_s += 1;
    }
    let mut win_e = range_e.saturating_add(pad).min(hay.len());
    while win_e > 0 && !hay.is_char_boundary(win_e) {
        win_e -= 1;
    }
    (win_s.saturating_add(needle_len) <= win_e).then_some((win_s, win_e))
}

fn overlaps_in_window(hay: &str, range_s: usize, range_e: usize, needle: &str) -> bool {
    overlap_window_bounds(hay, range_s, range_e, needle.len())
        .is_some_and(|(win_s, win_e)| hay[win_s..win_e].contains(needle))
}

fn matches_overlap_range(matches: &[(usize, usize)], range_s: usize, range_e: usize) -> bool {
    if range_s >= range_e {
        return false;
    }
    let idx = matches.partition_point(|&(_, end)| end <= range_s);
    idx < matches.len() && matches[idx].0 < range_e
}

fn any_match_near_span_pat(
    before: &str,
    matches: &[(usize, usize)],
    span_slice: &str,
    charge_scan: &mut impl FnMut(usize) -> bool,
) -> Option<bool> {
    use stdx::case::CaseExt as _;
    let lower = span_slice.fold_lower();
    let upper = span_slice.fold_upper();
    let pats = [
        Some(span_slice),
        (lower.as_str() != span_slice).then_some(lower.as_str()),
        (upper.as_str() != span_slice && upper.as_str() != lower.as_str())
            .then_some(upper.as_str()),
    ];
    for pat in pats.into_iter().flatten() {
        for &(p_s, p_e) in matches {
            let Some((win_s, win_e)) = overlap_window_bounds(before, p_s, p_e, pat.len()) else {
                continue;
            };
            if !charge_scan((win_e - win_s).max(1)) {
                return None;
            }
            if before[win_s..win_e].contains(pat) {
                return Some(true);
            }
        }
    }
    Some(false)
}

/// Per-`СтрЗаменить` scan cache that avoids rescanning full query strings for every `Overlap`
/// span on the same literal when checking whether `needle` touches each tracked span.
pub(crate) struct StrReplaceScanCache<'a> {
    src_const: Option<&'a str>,
    needle: &'a str,
    lit_matches: FxHashMap<usize, Vec<(usize, usize)>>,
    before_offsets: FxHashMap<usize, Option<usize>>,
    before_matches: Option<Vec<(usize, usize)>>,
}

impl<'a> StrReplaceScanCache<'a> {
    pub(crate) fn new(src_const: Option<&'a str>, needle: &'a str) -> Self {
        Self {
            src_const,
            needle,
            lit_matches: FxHashMap::default(),
            before_offsets: FxHashMap::default(),
            before_matches: None,
        }
    }

    pub(crate) fn touches_span(
        &mut self,
        lit_idx: usize,
        query_text: &str,
        span: TrackedQuerySpan,
        mut charge_scan: impl FnMut(usize) -> bool,
    ) -> bool {
        if self.needle.is_empty() {
            return false;
        }
        let (m_s, m_e) = (span.match_range.0 as usize, span.match_range.1 as usize);
        let Some(span_slice) = query_text.get(m_s..m_e) else {
            return false;
        };
        match span.match_kind {
            SpanMatchKind::WholeSegment => {
                let scan_cost = match self.src_const {
                    Some(before) if before != query_text => m_s.saturating_add(before.len()).max(1),
                    _ => m_e.saturating_sub(m_s).max(1),
                };
                charge_scan(scan_cost)
                    && str_replace_touches_span(query_text, span, self.src_const, self.needle)
            }
            SpanMatchKind::Overlap => {
                let Some(before) = self.src_const.filter(|&b| b != query_text) else {
                    return self.overlap_in_query_text(lit_idx, query_text, m_s, m_e, charge_scan);
                };
                let base_offset = match self.before_offsets.get(&lit_idx) {
                    Some(&cached) => cached,
                    None => {
                        if !charge_scan(before.len().max(1)) {
                            return false;
                        }
                        let found = before.find(query_text);
                        self.before_offsets.insert(lit_idx, found);
                        found
                    }
                };
                if let Some(base) = base_offset {
                    return self.overlap_in_before(before, base + m_s, base + m_e, charge_scan);
                }
                if self.before_matches.is_none() {
                    if !charge_scan(before.len().max(1)) {
                        return false;
                    }
                    let needle_len = self.needle.len();
                    self.before_matches = Some(
                        before
                            .match_indices(self.needle)
                            .map(|(pos, _)| (pos, pos + needle_len))
                            .collect(),
                    );
                }
                let few_matches = self.before_matches.as_ref().is_some_and(|m| m.len() <= 16);
                if few_matches {
                    let query_may_overlap =
                        self.overlap_in_query_text(lit_idx, query_text, m_s, m_e, &mut charge_scan);
                    if !query_may_overlap {
                        let matches = self.before_matches.as_deref().unwrap_or(&[]);
                        match any_match_near_span_pat(before, matches, span_slice, &mut charge_scan)
                        {
                            Some(false) | None => return false,
                            Some(true) => {}
                        }
                    }
                }
                if !charge_scan(m_s.saturating_add(before.len()).max(1)) {
                    return false;
                }
                if let Some((s, e)) = find_span_in_before(before, query_text, m_s, span_slice) {
                    let matches = self.before_matches.as_deref().unwrap_or(&[]);
                    return matches_overlap_range(matches, s, e);
                }
                self.overlap_in_query_text(lit_idx, query_text, m_s, m_e, charge_scan)
            }
        }
    }

    fn overlap_in_query_text(
        &mut self,
        lit_idx: usize,
        query_text: &str,
        m_s: usize,
        m_e: usize,
        mut charge_scan: impl FnMut(usize) -> bool,
    ) -> bool {
        const LARGE_NEEDLE_BYTES: usize = 256;
        let Some((win_s, win_e)) = overlap_window_bounds(query_text, m_s, m_e, self.needle.len())
        else {
            return false;
        };
        if self.needle.len() <= LARGE_NEEDLE_BYTES {
            return charge_scan((win_e - win_s).max(1))
                && query_text[win_s..win_e].contains(self.needle);
        }
        let matches = match self.lit_matches.entry(lit_idx) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                if !charge_scan(query_text.len().max(1)) {
                    return false;
                }
                let needle_len = self.needle.len();
                entry.insert(
                    query_text
                        .match_indices(self.needle)
                        .map(|(pos, _)| (pos, pos + needle_len))
                        .collect(),
                )
            }
        };
        charge_scan(1) && matches_overlap_range(matches, m_s, m_e)
    }

    fn overlap_in_before(
        &mut self,
        before: &str,
        range_s: usize,
        range_e: usize,
        mut charge_scan: impl FnMut(usize) -> bool,
    ) -> bool {
        const LARGE_NEEDLE_BYTES: usize = 256;
        let Some((win_s, win_e)) =
            overlap_window_bounds(before, range_s, range_e, self.needle.len())
        else {
            return false;
        };
        if self.needle.len() <= LARGE_NEEDLE_BYTES {
            return charge_scan((win_e - win_s).max(1))
                && before[win_s..win_e].contains(self.needle);
        }
        let matches = if let Some(ref cached) = self.before_matches {
            cached
        } else {
            if !charge_scan(before.len().max(1)) {
                return false;
            }
            let needle_len = self.needle.len();
            self.before_matches.insert(
                before.match_indices(self.needle).map(|(pos, _)| (pos, pos + needle_len)).collect(),
            )
        };
        charge_scan(1) && matches_overlap_range(matches, range_s, range_e)
    }
}

/// Checks whether replacing `needle` in a query containing `span` matches `span.match_range`
/// according to `span.match_kind` (either directly in `query_text`, or in the evolved `const_str`
/// after an earlier edit, concatenation, or `ВРег`/`НРег`).
pub(crate) fn str_replace_touches_span(
    query_text: &str,
    span: TrackedQuerySpan,
    src_const: Option<&str>,
    needle: &str,
) -> bool {
    if needle.is_empty() {
        return false;
    }
    let (m_s, m_e) = (span.match_range.0 as usize, span.match_range.1 as usize);
    let Some(span_slice) = query_text.get(m_s..m_e) else {
        return false;
    };
    match span.match_kind {
        SpanMatchKind::Overlap => {
            if let Some(before) = src_const {
                if before == query_text {
                    return overlaps_in_window(query_text, m_s, m_e, needle);
                }
                if let Some(base) = before.find(query_text) {
                    return overlaps_in_window(before, base + m_s, base + m_e, needle);
                }
                if let Some((s, e)) = find_span_in_before(before, query_text, m_s, span_slice) {
                    return overlaps_in_window(before, s, e, needle);
                }
            }
            overlaps_in_window(query_text, m_s, m_e, needle)
        }
        SpanMatchKind::WholeSegment => {
            if let Some(before) = src_const {
                if before != query_text {
                    if let Some((s, e)) = find_span_in_before(before, query_text, m_s, span_slice) {
                        if let Some(evolved) = before.get(s..e) {
                            return matches_whole_segment(evolved, needle);
                        }
                    }
                }
            }
            matches_whole_segment(span_slice, needle)
        }
    }
}

fn matches_whole_segment(slice: &str, needle: &str) -> bool {
    if needle.is_empty() || needle.len() > slice.len() {
        return false;
    }
    slice.match_indices(needle).any(|(pos, _)| {
        let left = slice[..pos].trim_end();
        let right = slice[pos + needle.len()..].trim_start();
        (left.is_empty() || left.ends_with('.')) && (right.is_empty() || right.starts_with('.'))
    })
}

fn find_span_in_before(
    before: &str,
    query_text: &str,
    m_s: usize,
    span_slice: &str,
) -> Option<(usize, usize)> {
    let occ_idx = query_text[..m_s].matches(span_slice).count();
    let find_pat = |pat: &str| {
        let mut matches = before.match_indices(pat);
        let first = matches.next()?;
        if occ_idx == 0 {
            return Some((first.0, first.0 + pat.len()));
        }
        if let Some((pos, _)) = matches.nth(occ_idx - 1) {
            return Some((pos, pos + pat.len()));
        }
        // Earlier `СтрЗаменить` may have removed preceding occurrences, leaving only this one.
        if before.match_indices(pat).nth(1).is_none() {
            return Some((first.0, first.0 + pat.len()));
        }
        None
    };
    use stdx::case::CaseExt as _;
    find_pat(span_slice)
        .or_else(|| find_pat(&span_slice.fold_lower()))
        .or_else(|| find_pat(&span_slice.fold_upper()))
}

pub(crate) fn slice_has_str_template_placeholder(slice: &str, value_args: usize) -> bool {
    if value_args == 0 {
        return false;
    }
    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if bytes.get(i + 1) == Some(&b'%') {
                i += 2;
                continue;
            }
            if let Some((num, len)) = hir_def::parse_str_template_placeholder(bytes, i) {
                if (1..=value_args).contains(&num) {
                    return true;
                }
                i += len;
                continue;
            }
        }
        i += 1;
    }
    false
}

pub(crate) fn bounded_str_replace(
    hay: &str,
    from: &str,
    to: &str,
    max_bytes: usize,
) -> Option<String> {
    if from.is_empty() {
        return (hay.len() <= max_bytes).then(|| hay.to_owned());
    }
    let mut out = String::new();
    let mut last = 0;
    for (start, matched) in hay.match_indices(from) {
        let prefix_len = start - last;
        if out.len().saturating_add(prefix_len).saturating_add(to.len()) > max_bytes {
            return None;
        }
        out.push_str(&hay[last..start]);
        out.push_str(to);
        last = start + matched.len();
    }
    let tail_len = hay.len() - last;
    if out.len().saturating_add(tail_len) > max_bytes {
        return None;
    }
    out.push_str(&hay[last..]);
    Some(out)
}
