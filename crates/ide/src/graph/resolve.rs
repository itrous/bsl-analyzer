//! Streaming bounded ranking for `graph(action="resolve")` durable ids.

use serde::Serialize;
use stdx::case::CaseExt;

/// Split a durable id into `(prefix, name_segment)` where `prefix` is empty or
/// ends with `"::"` / `'/'` and `name_segment == resolve_name_segment(id)`.
pub fn split_resolve_prefix(id: &str) -> (&str, &str) {
    if let Some(pos) = id.rfind("::") {
        return (&id[..pos + 2], &id[pos + 2..]);
    }
    if let Some(pos) = id.rfind('/') {
        return (&id[..pos + 1], &id[pos + 1..]);
    }
    ("", id)
}

/// The trailing name segment of a durable id: the part after the last `::` (a file
/// module's member separator) or, failing that, the last `/`. Used by
/// [`rank_resolve_candidates`] to match a bare method/object name against full ids.
pub fn resolve_name_segment(id: &str) -> &str {
    split_resolve_prefix(id).1
}

/// A single near-miss candidate for [`ResolveResult`]: a durable id that an agent's
/// `query` could have meant, with the match strength that surfaced it.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolveCandidate {
    pub id: String,
    pub kind: &'static str,
    /// How `query` matched: `exact` | `case_insensitive` | `name` | `substring`
    /// (strongest first).
    #[serde(rename = "match")]
    pub match_kind: &'static str,
}

/// The result of `graph(action=resolve)`: the candidate durable ids an imprecise
/// `query` (wrong casing, bare name, or partial id) could resolve to, so an agent can
/// recover from a `not_found` without guessing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolveResult {
    pub query: String,
    pub candidates: Vec<ResolveCandidate>,
    /// Total distinct candidates matched before the `limit` cap. `candidates` is the
    /// top-`limit` slice; `total` lets an agent see that a frequent name has many more
    /// matches than shown, instead of treating the capped list as exhaustive.
    pub total: usize,
    /// `true` when the cap dropped candidates (`total` exceeds `candidates.len()`), so the
    /// shown list is a partial view — refine the query or use `search_code`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl ResolveResult {
    /// Assemble a result from the ranker output (`candidates` already capped, `total` the
    /// pre-cap match count), deriving `truncated` from the two.
    pub fn new(query: &str, candidates: Vec<ResolveCandidate>, total: usize) -> Self {
        let truncated = total > candidates.len();
        Self { query: query.to_string(), candidates, total, truncated }
    }
}

#[derive(Eq, PartialEq)]
struct RankedCandidate {
    rank: u8,
    candidate: ResolveCandidate,
}

impl Ord for RankedCandidate {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Max-heap on `(rank, id)`: the worst element among the top-`limit` sits at the root
        // so it can be evicted in O(log limit) when a stronger candidate arrives.
        self.rank.cmp(&other.rank).then_with(|| self.candidate.id.cmp(&other.candidate.id))
    }
}

impl PartialOrd for RankedCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Streaming bounded ranker for durable graph ids against an imprecise `query`.
///
/// Reuses case-folding scratch buffers so non-matching ids allocate nothing and keeps at
/// most `limit` candidates in memory regardless of how many rows match.
pub struct ResolveRanker {
    query: String,
    q_lower: String,
    query_has_dot: bool,
    query_has_sep: bool,
    limit: usize,
    total: usize,
    lower_buf: String,
    seg_buf: String,
    prefix_lower_buf: String,
    id_buf: String,
    sym_lower_buf: String,
    heap: std::collections::BinaryHeap<RankedCandidate>,
}

impl ResolveRanker {
    pub fn new(query: &str, limit: usize) -> Self {
        Self {
            query: query.to_owned(),
            q_lower: query.fold_lower(),
            query_has_dot: query.contains('.'),
            query_has_sep: query.contains('/') || query.contains(':'),
            limit,
            total: 0,
            lower_buf: String::new(),
            seg_buf: String::new(),
            prefix_lower_buf: String::new(),
            id_buf: String::new(),
            sym_lower_buf: String::new(),
            heap: std::collections::BinaryHeap::with_capacity(limit.min(1024)),
        }
    }

    /// Match `id` against `query`, returning `(rank, match_kind)` if it matches.
    /// Allocates nothing for non-matching non-qualified ids.
    pub fn match_id(&mut self, id: &str) -> Option<(u8, &'static str)> {
        if self.query.is_empty() {
            return None;
        }
        let aliases = if self.query_has_dot {
            crate::name_lookup::qualified_id_aliases(id)
        } else {
            [None, None]
        };
        if id == self.query || aliases.iter().flatten().any(|a| a == &self.query) {
            return Some((0, "exact"));
        }
        let context_free = stdx::case::fold_lower_into_context_free(id, &mut self.lower_buf);
        if self.lower_buf == self.q_lower
            || aliases.iter().flatten().any(|a| {
                stdx::case::fold_lower_into(a, &mut self.sym_lower_buf);
                self.sym_lower_buf == self.q_lower
            })
        {
            return Some((1, "case_insensitive"));
        }
        let seg_matches = if context_free {
            resolve_name_segment(&self.lower_buf) == self.q_lower
        } else {
            // Contextual Unicode mappings (e.g. Greek final sigma across `::`)
            // can fold the standalone name segment differently from the full id.
            stdx::case::fold_lower_into(resolve_name_segment(id), &mut self.seg_buf);
            self.seg_buf == self.q_lower
        };
        if seg_matches {
            return Some((2, "name"));
        }
        if self.lower_buf.contains(self.q_lower.as_str()) {
            return Some((3, "substring"));
        }
        None
    }

    /// Whether a match at `(rank, prefix + suffix)` can enter the bounded top-`limit` heap.
    #[inline]
    fn would_enter_heap_parts(&self, rank: u8, prefix: &str, suffix: &str) -> bool {
        if self.limit == 0 {
            return false;
        }
        if self.heap.len() < self.limit {
            return true;
        }
        let Some(worst) = self.heap.peek() else {
            return true;
        };
        match rank.cmp(&worst.rank) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => {
                // Compare `prefix + suffix` lexicographically against `worst.candidate.id`
                // without allocating a combined String.
                let worst_id = worst.candidate.id.as_bytes();
                let prefix_bytes = prefix.as_bytes();
                let common = prefix_bytes.len().min(worst_id.len());
                match prefix_bytes[..common].cmp(&worst_id[..common]) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Greater => false,
                    std::cmp::Ordering::Equal => {
                        if prefix_bytes.len() > worst_id.len() {
                            false
                        } else {
                            suffix.as_bytes() < &worst_id[prefix_bytes.len()..]
                        }
                    }
                }
            }
        }
    }

    /// Match and record a contiguous group of ids that share `prefix` (where
    /// `prefix` is empty or ends with `'/'` / `"::"` and each `suffix` is
    /// `resolve_name_segment(id)`).
    ///
    /// Folds `prefix` once per group and, for separator-free non-dotted queries,
    /// matches solely against `prefix_contains_q` and `fold_lower(suffix)` without
    /// allocating full id strings for rejected candidates.
    pub fn push_prefix_group<'a>(
        &mut self,
        prefix: &str,
        kind: &'static str,
        suffixes: impl Iterator<Item = &'a str>,
    ) {
        if self.query.is_empty() {
            return;
        }
        if prefix.is_empty() {
            for suffix in suffixes {
                if let Some((rank, match_kind)) = self.match_id(suffix) {
                    if self.would_enter_heap_parts(rank, "", suffix) {
                        self.push_matched(suffix.to_owned(), kind, rank, match_kind);
                    } else {
                        self.total += 1;
                    }
                }
            }
            return;
        }

        let prefix_cf =
            stdx::case::fold_lower_into_context_free(prefix, &mut self.prefix_lower_buf);

        if prefix_cf && !self.query_has_dot && !self.query_has_sep {
            // `prefix` ends with `'/'` or `"::"` while `query` contains neither, so
            // `id == query` / `id_lower == q_lower` are impossible and no substring
            // match can cross the `prefix`/`suffix` boundary when both parts are
            // context-free ASCII / Russian Cyrillic.
            let prefix_contains_q = self.prefix_lower_buf.contains(self.q_lower.as_str());
            for suffix in suffixes {
                let suffix_cf =
                    stdx::case::fold_lower_into_context_free(suffix, &mut self.lower_buf);
                let matched = if suffix_cf {
                    if self.lower_buf == self.q_lower {
                        Some((2u8, "name"))
                    } else if prefix_contains_q || self.lower_buf.contains(self.q_lower.as_str()) {
                        Some((3u8, "substring"))
                    } else {
                        None
                    }
                } else {
                    self.id_buf.clear();
                    self.id_buf.push_str(prefix);
                    self.id_buf.push_str(suffix);
                    let id = std::mem::take(&mut self.id_buf);
                    let res = self.match_id(&id);
                    self.id_buf = id;
                    res
                };
                if let Some((rank, match_kind)) = matched {
                    if self.would_enter_heap_parts(rank, prefix, suffix) {
                        let mut owned = String::with_capacity(prefix.len() + suffix.len());
                        owned.push_str(prefix);
                        owned.push_str(suffix);
                        self.push_matched(owned, kind, rank, match_kind);
                    } else {
                        self.total += 1;
                    }
                }
            }
            return;
        }

        // General path (`query` contains `.`, `/`, or `:`, or `prefix` has non-context-free
        // Unicode): reuse scratch buffers for `id` and `prefix_lower`, delegating to
        // `match_id` whenever contextual Unicode folding could affect `prefix + suffix`.
        self.id_buf.clear();
        self.id_buf.push_str(prefix);
        let prefix_len = prefix.len();
        let prefix_lower_len = self.prefix_lower_buf.len();
        let mut suffix_lower = String::new();
        for suffix in suffixes {
            self.id_buf.truncate(prefix_len);
            self.id_buf.push_str(suffix);

            let matched = if !prefix_cf {
                let id = std::mem::take(&mut self.id_buf);
                let res = self.match_id(&id);
                self.id_buf = id;
                res
            } else {
                let aliases = if self.query_has_dot {
                    crate::name_lookup::qualified_id_aliases(&self.id_buf)
                } else {
                    [None, None]
                };
                if self.id_buf == self.query
                    || aliases.iter().flatten().any(|a| a == &self.query)
                {
                    Some((0u8, "exact"))
                } else if stdx::case::fold_lower_into_context_free(suffix, &mut suffix_lower) {
                    self.lower_buf.clear();
                    self.lower_buf.reserve(prefix_lower_len + suffix_lower.len());
                    self.lower_buf.push_str(&self.prefix_lower_buf);
                    self.lower_buf.push_str(&suffix_lower);
                    if self.lower_buf == self.q_lower
                        || aliases.iter().flatten().any(|a| {
                            stdx::case::fold_lower_into(a, &mut self.sym_lower_buf);
                            self.sym_lower_buf == self.q_lower
                        })
                    {
                        Some((1u8, "case_insensitive"))
                    } else if suffix_lower == self.q_lower {
                        Some((2u8, "name"))
                    } else if self.lower_buf.contains(self.q_lower.as_str()) {
                        Some((3u8, "substring"))
                    } else {
                        None
                    }
                } else {
                    let id = std::mem::take(&mut self.id_buf);
                    let res = self.match_id(&id);
                    self.id_buf = id;
                    res
                }
            };

            if let Some((rank, match_kind)) = matched {
                if self.would_enter_heap_parts(rank, prefix, suffix) {
                    let owned = self.id_buf.clone();
                    self.push_matched(owned, kind, rank, match_kind);
                } else {
                    self.total += 1;
                }
            }
        }
    }

    /// Merge another ranker built over a disjoint partition of nodes.
    pub fn merge_from(&mut self, other: Self) {
        self.total += other.total;
        if self.limit == 0 {
            return;
        }
        for entry in other.heap {
            if self.heap.len() < self.limit {
                self.heap.push(entry);
            } else if let Some(worst) = self.heap.peek() {
                if entry < *worst {
                    self.heap.pop();
                    self.heap.push(entry);
                }
            }
        }
    }

    /// Record a candidate already matched via [`Self::match_id`].
    pub fn push_matched(
        &mut self,
        id: String,
        kind: &'static str,
        rank: u8,
        match_kind: &'static str,
    ) {
        self.total += 1;
        if self.limit == 0 {
            return;
        }
        if self.heap.len() < self.limit {
            self.heap.push(RankedCandidate {
                rank,
                candidate: ResolveCandidate { id, kind, match_kind },
            });
            return;
        }
        if let Some(worst) = self.heap.peek() {
            if (rank, id.as_str()) < (worst.rank, worst.candidate.id.as_str()) {
                self.heap.pop();
                self.heap.push(RankedCandidate {
                    rank,
                    candidate: ResolveCandidate { id, kind, match_kind },
                });
            }
        }
    }

    /// Check and record a single `(id, kind)` candidate.
    pub fn push(&mut self, id: String, kind: &'static str) {
        if let Some((rank, match_kind)) = self.match_id(&id) {
            self.push_matched(id, kind, rank, match_kind);
        }
    }

    /// Return the top-`limit` candidates in `(rank, id)` ascending order and the total count.
    pub fn finish(self) -> (Vec<ResolveCandidate>, usize) {
        let sorted: Vec<ResolveCandidate> =
            self.heap.into_sorted_vec().into_iter().map(|entry| entry.candidate).collect();
        (sorted, self.total)
    }
}

/// Rank durable ids against an imprecise `query`, strongest match first then id-ascending,
/// capped at `limit`. Both serve paths (in-memory [`crate::Analysis::graph_resolve`] and SQLite)
/// feed their full `(id, kind)` node set through this one ranker, so the candidate lists
/// stay byte-identical regardless of scan order. An empty `query` matches nothing.
///
/// Returns the top-`limit` candidates together with the total number of distinct matches
/// before the cap, so a frequent name (thousands of `ПриСозданииНаСервере`) is not silently
/// presented as if the top 20 were the whole set.
pub fn rank_resolve_candidates(
    nodes: impl Iterator<Item = (String, &'static str)>,
    query: &str,
    limit: usize,
) -> (Vec<ResolveCandidate>, usize) {
    if query.is_empty() {
        return (Vec::new(), 0);
    }
    let mut ranker = ResolveRanker::new(query, limit);
    for (id, kind) in nodes {
        ranker.push(id, kind);
    }
    ranker.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contextual_unicode_final_sigma_agrees_between_push_and_prefix_group() {
        let id = "method/file/П.bsl::Σ";
        let (prefix, suffix) = split_resolve_prefix(id);
        for query in ["σ", "ς", "method/file/п.bsl::ς", "method/file/п.bsl::σ", "п.bsl::ς"] {
            let mut direct = ResolveRanker::new(query, 10);
            direct.push(id.to_owned(), "method");
            let mut grouped = ResolveRanker::new(query, 10);
            grouped.push_prefix_group(prefix, "method", std::iter::once(suffix));
            assert_eq!(grouped.finish(), direct.finish(), "mismatch for query={query:?}");
        }
    }
}
