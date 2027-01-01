//! String-replace and template span-matching helpers for query-text dataflow.

use rustc_hash::FxHashMap;

use crate::query_text_dataflow::{SpanMatchKind, TrackedQuerySpan};

fn matches_overlap_range(matches: &[(usize, usize)], range_s: usize, range_e: usize) -> bool {
    if range_s >= range_e {
        return false;
    }
    let idx = matches.partition_point(|&(_, end)| end <= range_s);
    idx < matches.len() && matches[idx].0 < range_e
}

fn aligned_window(hay: &str, raw_s: usize, raw_e: usize, min_len: usize) -> Option<(usize, usize)> {
    if min_len == 0 {
        return None;
    }
    let win_s = hay.ceil_char_boundary(raw_s.min(hay.len()));
    let win_e = hay.floor_char_boundary(raw_e.min(hay.len()));
    (win_s.saturating_add(min_len) <= win_e).then_some((win_s, win_e))
}

fn check_merged_window(
    before: &str,
    raw_s: usize,
    raw_e: usize,
    pat: &str,
    charge_scan: &mut impl FnMut(usize) -> bool,
) -> Option<bool> {
    let Some((win_s, win_e)) = aligned_window(before, raw_s, raw_e, pat.len()) else {
        return Some(false);
    };
    if !charge_scan((win_e - win_s).max(1)) {
        return None;
    }
    Some(before[win_s..win_e].contains(pat))
}

fn pat_overlaps_any_match(
    before: &str,
    matches: &[(usize, usize)],
    pat: &str,
    charge_scan: &mut impl FnMut(usize) -> bool,
) -> Option<bool> {
    if pat.is_empty() || matches.is_empty() {
        return Some(false);
    }
    let pad = pat.len().saturating_sub(1);
    let mut cur: Option<(usize, usize)> = None;
    for &(p_s, p_e) in matches {
        let s = p_s.saturating_sub(pad);
        let e = p_e.saturating_add(pad).min(before.len());
        match cur {
            Some((cs, ce)) if s <= ce => cur = Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                if check_merged_window(before, cs, ce, pat, charge_scan)? {
                    return Some(true);
                }
                cur = Some((s, e));
            }
            None => cur = Some((s, e)),
        }
    }
    match cur {
        Some((cs, ce)) => check_merged_window(before, cs, ce, pat, charge_scan),
        None => Some(false),
    }
}

/// Per-`СтрЗаменить` scan cache shared across tracked spans and whole-literal checks.
///
/// When `src_const` is known or a literal is still verbatim from byte 0 (e.g. a join of
/// unmodified literals or a literal exceeding `MAX_CONST_STR_BYTES`), match positions are
/// computed once with exact left-to-right non-overlapping `match_indices`. When `src_const` is
/// `None` and the literal was previously altered, `Overlap` checks the local overlap window
/// around the span because an unknown prefix edit may have shifted earlier matches.
pub(crate) struct StrReplaceScanCache<'a> {
    src_const: Option<&'a str>,
    needle: &'a str,
    lit_matches: FxHashMap<usize, Vec<(usize, usize)>>,
    lit_contains: FxHashMap<usize, bool>,
    before_offsets: FxHashMap<usize, Option<usize>>,
    before_matches: Option<Vec<(usize, usize)>>,
    span_in_before: FxHashMap<(usize, usize, usize), Option<(usize, usize)>>,
    pat_near_before: FxHashMap<&'a str, bool>,
}

impl<'a> StrReplaceScanCache<'a> {
    pub(crate) fn new(src_const: Option<&'a str>, needle: &'a str) -> Self {
        Self {
            src_const,
            needle,
            lit_matches: FxHashMap::default(),
            lit_contains: FxHashMap::default(),
            before_offsets: FxHashMap::default(),
            before_matches: None,
            span_in_before: FxHashMap::default(),
            pat_near_before: FxHashMap::default(),
        }
    }

    pub(crate) fn lit_contains_needle(
        &mut self,
        lit_idx: usize,
        query_text: &str,
        mut charge_scan: impl FnMut(usize) -> bool,
    ) -> bool {
        if let Some(before) = self.src_const {
            if !self.ensure_before_matches(before, &mut charge_scan) {
                return false;
            }
            return self.before_matches.as_deref().is_some_and(|m| !m.is_empty());
        }
        if let Some(matches) = self.lit_matches.get(&lit_idx) {
            return !matches.is_empty();
        }
        if let Some(&cached) = self.lit_contains.get(&lit_idx) {
            return cached;
        }
        let found = charge_scan(query_text.len()) && query_text.contains(self.needle);
        self.lit_contains.insert(lit_idx, found);
        found
    }

    pub(crate) fn touches_span(
        &mut self,
        lit_idx: usize,
        query_text: &'a str,
        span: TrackedQuerySpan,
        lit_is_verbatim: bool,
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
                let Some(before) = self.src_const.filter(|&b| b != query_text) else {
                    return charge_scan(m_e.saturating_sub(m_s).max(1))
                        && matches_whole_segment(span_slice, self.needle);
                };
                if !self.ensure_before_matches(before, &mut charge_scan) {
                    return false;
                }
                let fallback_matches = charge_scan(m_e.saturating_sub(m_s).max(1))
                    && matches_whole_segment(span_slice, self.needle);
                if !fallback_matches {
                    match self.span_pat_overlaps_before(before, span_slice, &mut charge_scan) {
                        Some(false) | None => return false,
                        Some(true) => {}
                    }
                }
                let Some(pos) = self.locate_span_in_before(
                    (lit_idx, m_s, m_e),
                    query_text,
                    before,
                    span_slice,
                    &mut charge_scan,
                ) else {
                    return false;
                };
                if let Some((s, e)) = pos {
                    if let Some(evolved) = before.get(s..e) {
                        return matches_whole_segment(evolved, self.needle);
                    }
                }
                fallback_matches
            }
            SpanMatchKind::Overlap => {
                let Some(before) = self.src_const else {
                    if lit_is_verbatim {
                        return self.overlap_in_verbatim_lit(
                            lit_idx,
                            query_text,
                            m_s,
                            m_e,
                            &mut charge_scan,
                        );
                    }
                    return self.overlap_with_unknown_prefix(
                        lit_idx,
                        query_text,
                        m_s,
                        m_e,
                        &mut charge_scan,
                    );
                };
                if !self.ensure_before_matches(before, &mut charge_scan) {
                    return false;
                }
                if before == query_text {
                    let matches = self.before_matches.as_deref().unwrap_or(&[]);
                    return charge_scan(1) && matches_overlap_range(matches, m_s, m_e);
                }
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
                    let matches = self.before_matches.as_deref().unwrap_or(&[]);
                    return charge_scan(1)
                        && matches_overlap_range(matches, base + m_s, base + m_e);
                }
                let query_may_overlap = self.overlap_with_unknown_prefix(
                    lit_idx,
                    query_text,
                    m_s,
                    m_e,
                    &mut charge_scan,
                );
                if !query_may_overlap {
                    match self.span_pat_overlaps_before(before, span_slice, &mut charge_scan) {
                        Some(false) | None => return false,
                        Some(true) => {}
                    }
                }
                let Some(pos) = self.locate_span_in_before(
                    (lit_idx, m_s, m_e),
                    query_text,
                    before,
                    span_slice,
                    &mut charge_scan,
                ) else {
                    return false;
                };
                if let Some((s, e)) = pos {
                    let matches = self.before_matches.as_deref().unwrap_or(&[]);
                    return matches_overlap_range(matches, s, e);
                }
                query_may_overlap
            }
        }
    }

    fn ensure_before_matches(
        &mut self,
        before: &str,
        charge_scan: &mut impl FnMut(usize) -> bool,
    ) -> bool {
        if self.before_matches.is_some() {
            return true;
        }
        if !charge_scan(before.len().max(1)) {
            return false;
        }
        let needle_len = self.needle.len();
        self.before_matches = Some(
            before.match_indices(self.needle).map(|(pos, _)| (pos, pos + needle_len)).collect(),
        );
        true
    }

    fn overlap_in_verbatim_lit(
        &mut self,
        lit_idx: usize,
        query_text: &str,
        m_s: usize,
        m_e: usize,
        charge_scan: &mut impl FnMut(usize) -> bool,
    ) -> bool {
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

    fn span_pat_overlaps_before(
        &mut self,
        before: &str,
        span_slice: &'a str,
        charge_scan: &mut impl FnMut(usize) -> bool,
    ) -> Option<bool> {
        if let Some(&cached) = self.pat_near_before.get(span_slice) {
            return Some(cached);
        }
        let matches = self.before_matches.as_deref().unwrap_or(&[]);
        if matches.is_empty() {
            self.pat_near_before.insert(span_slice, false);
            return Some(false);
        }
        use stdx::case::CaseExt as _;
        let lower = span_slice.fold_lower();
        let upper = span_slice.fold_upper();
        let pats = [
            Some(span_slice),
            (lower.as_str() != span_slice).then_some(lower.as_str()),
            (upper.as_str() != span_slice && upper.as_str() != lower.as_str())
                .then_some(upper.as_str()),
        ];
        if self.needle.len() == 1 {
            if !charge_scan(span_slice.len().max(1)) {
                return None;
            }
            let any_contains = pats.into_iter().flatten().any(|pat| pat.contains(self.needle));
            self.pat_near_before.insert(span_slice, any_contains);
            return Some(any_contains);
        }
        for pat in pats.into_iter().flatten() {
            if pat_overlaps_any_match(before, matches, pat, charge_scan)? {
                self.pat_near_before.insert(span_slice, true);
                return Some(true);
            }
        }
        self.pat_near_before.insert(span_slice, false);
        Some(false)
    }

    fn locate_span_in_before(
        &mut self,
        key: (usize, usize, usize),
        query_text: &str,
        before: &str,
        span_slice: &str,
        charge_scan: &mut impl FnMut(usize) -> bool,
    ) -> Option<Option<(usize, usize)>> {
        if let Some(&cached) = self.span_in_before.get(&key) {
            return Some(cached);
        }
        let m_s = key.1;
        if !charge_scan(m_s.saturating_add(before.len()).max(1)) {
            return None;
        }
        let found = find_span_in_before(before, query_text, m_s, span_slice);
        self.span_in_before.insert(key, found);
        Some(found)
    }

    fn overlap_with_unknown_prefix(
        &mut self,
        lit_idx: usize,
        query_text: &str,
        m_s: usize,
        m_e: usize,
        charge_scan: &mut impl FnMut(usize) -> bool,
    ) -> bool {
        const LARGE_NEEDLE_BYTES: usize = 256;
        if m_s >= m_e || m_e > query_text.len() {
            return false;
        }
        let pad = self.needle.len().saturating_sub(1);
        let Some((win_s, win_e)) = aligned_window(
            query_text,
            m_s.saturating_sub(pad),
            m_e.saturating_add(pad),
            self.needle.len(),
        ) else {
            return false;
        };
        if self.needle.len() > LARGE_NEEDLE_BYTES
            && !self.lit_contains_needle(lit_idx, query_text, &mut *charge_scan)
        {
            return false;
        }
        charge_scan((win_e - win_s).max(1)) && query_text[win_s..win_e].contains(self.needle)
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

/// Summary of a constant `СтрШаблон` template string for checking whether a value
/// argument is embedded in non-empty surrounding text.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct StrTemplateLayout {
    pub(crate) has_literal_text: bool,
    pub(crate) slot_counts: [u8; 10],
}

impl StrTemplateLayout {
    /// For each 0-based argument slot given `(definite_non_empty, possible_non_empty)`,
    /// returns `(definitely_embedded, possibly_embedded)`.
    pub(crate) fn classify_slots(&self, args: &[(bool, bool)]) -> [(bool, bool); 10] {
        let (mut definite_total, mut possible_total) = (0usize, 0usize);
        for (j, &(def, pos)) in args.iter().enumerate() {
            if self.slot_counts.get(j).copied().unwrap_or(0) > 0 {
                definite_total += usize::from(def);
                possible_total += usize::from(pos);
            }
        }
        let mut out = [(false, false); 10];
        for (j, &(def, pos)) in args.iter().enumerate().take(10) {
            let count = self.slot_counts[j];
            if count == 0 {
                continue;
            }
            let other_def = definite_total > usize::from(def);
            let other_pos = possible_total > usize::from(pos);
            let definite = self.has_literal_text || count >= 2 || other_def;
            out[j] = (definite, definite || other_pos);
        }
        out
    }

    pub(crate) fn result_may_be_empty(&self, args: &[(bool, bool)]) -> bool {
        !self.has_literal_text
            && args
                .iter()
                .enumerate()
                .all(|(j, &(def, _))| self.slot_counts.get(j).copied().unwrap_or(0) == 0 || !def)
    }
}

pub(crate) fn str_replace_embeds_replacement(hay: &str, needle: &str) -> bool {
    !needle.is_empty()
        && hay.split_once(needle).is_some_and(|(before, after)| {
            after.contains(needle) || !before.trim().is_empty() || !after.trim().is_empty()
        })
}

pub(crate) fn scan_str_template_layout(tpl: &str) -> StrTemplateLayout {
    let mut layout = StrTemplateLayout::default();
    let bytes = tpl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if bytes.get(i + 1) == Some(&b'%') {
                layout.has_literal_text = true;
                i += 2;
                continue;
            }
            if let Some((num, len)) = hir_def::parse_str_template_placeholder(bytes, i) {
                if let Some(count) = num.checked_sub(1).and_then(|s| layout.slot_counts.get_mut(s))
                {
                    *count = count.saturating_add(1).min(2);
                }
                i += len;
                continue;
            }
        }
        let Some(ch) = tpl[i..].chars().next() else {
            break;
        };
        if !ch.is_whitespace() {
            layout.has_literal_text = true;
        }
        i += ch.len_utf8();
    }
    layout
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
