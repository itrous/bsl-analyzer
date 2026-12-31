use std::sync::Arc;

use bsl_types::kind::{TypeId, TypeKind};
use cfg::{CfgEdgeType, CfgVertex};
use dataflow::Lattice;
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx};
use hir_def::{BindingId, ExprId, IdConversion, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::db::HirDatabase;
use crate::infer::InferOwnerResult;
use crate::method_lookup::projection_of_query_receiver_id;
use crate::query_text_dataflow::{SpanMatchKind, TrackedQuerySpan, MAX_CONST_STR_BYTES};
use crate::query_text_executed::is_any_of;

/// Sparse sorted bitset of tracked item or literal indices so singletons stay O(1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BitSet(Vec<(u32, u64)>);

impl BitSet {
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn word_len(&self) -> usize {
        self.0.len()
    }

    pub(crate) fn insert(&mut self, idx: usize) {
        let word = (idx / 64) as u32;
        let bit = 1u64 << (idx % 64);
        match self.0.binary_search_by_key(&word, |&(w, _)| w) {
            Ok(pos) => self.0[pos].1 |= bit,
            Err(pos) => self.0.insert(pos, (word, bit)),
        }
    }

    pub(crate) fn contains(&self, idx: usize) -> bool {
        let word = (idx / 64) as u32;
        let bit = 1u64 << (idx % 64);
        self.0.binary_search_by_key(&word, |&(w, _)| w).is_ok_and(|pos| (self.0[pos].1 & bit) != 0)
    }

    pub(crate) fn union_in_place(&mut self, other: &Self) {
        if other.0.is_empty() {
            return;
        }
        if self.0.is_empty() {
            self.0.extend_from_slice(&other.0);
            return;
        }
        if other.0.len() == 1 {
            let (word, bits) = other.0[0];
            match self.0.binary_search_by_key(&word, |&(w, _)| w) {
                Ok(pos) => self.0[pos].1 |= bits,
                Err(pos) => self.0.insert(pos, (word, bits)),
            }
            return;
        }
        let mut merged = Vec::with_capacity(self.0.len() + other.0.len());
        let (mut i, mut j) = (0, 0);
        while i < self.0.len() && j < other.0.len() {
            let (wa, ba) = self.0[i];
            let (wb, bb) = other.0[j];
            if wa < wb {
                merged.push((wa, ba));
                i += 1;
            } else if wb < wa {
                merged.push((wb, bb));
                j += 1;
            } else {
                merged.push((wa, ba | bb));
                i += 1;
                j += 1;
            }
        }
        merged.extend_from_slice(&self.0[i..]);
        merged.extend_from_slice(&other.0[j..]);
        self.0 = merged;
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().flat_map(|&(word, mut bits)| {
            std::iter::from_fn(move || {
                if bits == 0 {
                    return None;
                }
                let tz = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                Some((word as usize) * 64 + tz)
            })
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LitOrigin {
    pub(crate) spans: BitSet,
    pub(crate) templated: BitSet,
    pub(crate) whole_lits: BitSet,
    pub(crate) modified_lits: BitSet,
    pub(crate) rewritten_branch_lits: BitSet,
    pub(crate) const_str: Option<Arc<str>>,
    pub(crate) must_string: bool,
}

impl LitOrigin {
    pub(crate) fn const_only(text: &str) -> Self {
        let const_str = (text.len() <= MAX_CONST_STR_BYTES).then(|| Arc::from(text));
        Self {
            spans: BitSet::default(),
            templated: BitSet::default(),
            whole_lits: BitSet::default(),
            modified_lits: BitSet::default(),
            rewritten_branch_lits: BitSet::default(),
            const_str,
            must_string: true,
        }
    }

    pub(crate) fn strip_for_invalidation(&mut self) -> bool {
        self.spans = BitSet::default();
        self.templated = BitSet::default();
        self.modified_lits = BitSet::default();
        self.const_str = None;
        self.must_string = false;
        !self.whole_lits.is_empty()
    }

    pub(crate) fn has_origin_facts(&self) -> bool {
        !self.spans.is_empty()
            || !self.whole_lits.is_empty()
            || !self.modified_lits.is_empty()
            || !self.rewritten_branch_lits.is_empty()
    }

    pub(crate) fn has_facts(&self) -> bool {
        self.has_origin_facts() || self.const_str.is_some()
    }

    pub(crate) fn work_weight(&self) -> usize {
        1usize
            .saturating_add(self.spans.word_len())
            .saturating_add(self.templated.word_len())
            .saturating_add(self.whole_lits.word_len())
            .saturating_add(self.modified_lits.word_len())
            .saturating_add(self.rewritten_branch_lits.word_len())
            .saturating_add(usize::from(self.const_str.is_some()))
    }

    pub(crate) fn union_in_place(&mut self, other: &Self) {
        self.spans.union_in_place(&other.spans);
        self.templated.union_in_place(&other.templated);
        self.whole_lits.union_in_place(&other.whole_lits);
        self.modified_lits.union_in_place(&other.modified_lits);
        self.rewritten_branch_lits.union_in_place(&other.rewritten_branch_lits);
        if self.const_str != other.const_str {
            self.const_str = None;
        }
        self.must_string &= other.must_string;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EvalUse {
    ReadValue,
    AliasQuery,
    Discard,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AbsVal {
    pub(crate) text: LitOrigin,
    pub(crate) query_text: LitOrigin,
    pub(crate) non_target_whole_lits: BitSet,
    pub(crate) is_query: bool,
    pub(crate) is_fresh_query: bool,
}

impl AbsVal {
    pub(crate) fn from_text(text: LitOrigin) -> Self {
        Self {
            text,
            query_text: LitOrigin::default(),
            non_target_whole_lits: BitSet::default(),
            is_query: false,
            is_fresh_query: false,
        }
    }

    pub(crate) fn from_fresh_query(query_text: LitOrigin) -> Self {
        Self {
            text: LitOrigin::default(),
            query_text,
            non_target_whole_lits: BitSet::default(),
            is_query: true,
            is_fresh_query: true,
        }
    }

    pub(crate) fn union_in_place(&mut self, other: &Self) {
        self.text.union_in_place(&other.text);
        self.query_text.union_in_place(&other.query_text);
        self.non_target_whole_lits.union_in_place(&other.non_target_whole_lits);
        self.is_query &= other.is_query;
        self.is_fresh_query &= other.is_fresh_query;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OriginState {
    pub(crate) vars: FxHashMap<String, LitOrigin>,
    pub(crate) query_texts: FxHashMap<String, LitOrigin>,
    pub(crate) escaped_lits: BitSet,
    pub(crate) must_queries: FxHashSet<String>,
    pub(crate) unshared_queries: FxHashSet<String>,
    pub(crate) possibly_rebound: FxHashSet<String>,
    pub(crate) assigned_non_query: FxHashSet<String>,
    pub(crate) module_vars_rebound: bool,
}

impl OriginState {
    pub(crate) fn set_var(&mut self, var: String, val: LitOrigin) {
        if !val.has_facts() {
            self.vars.remove(&var);
        } else {
            self.vars.insert(var, val);
        }
    }

    pub(crate) fn set_query_text(&mut self, var: String, val: LitOrigin) {
        if !val.has_facts() {
            self.query_texts.remove(&var);
        } else {
            self.query_texts.insert(var, val);
        }
    }

    pub(crate) fn kill_var(&mut self, var: &str) {
        self.vars.remove(var);
        self.query_texts.remove(var);
        self.must_queries.remove(var);
        self.unshared_queries.remove(var);
        self.possibly_rebound.remove(var);
        self.assigned_non_query.remove(var);
    }

    pub(crate) fn read_var(&self, var: &str) -> AbsVal {
        AbsVal {
            text: self.vars.get(var).cloned().unwrap_or_default(),
            query_text: self.query_texts.get(var).cloned().unwrap_or_default(),
            non_target_whole_lits: BitSet::default(),
            is_query: self.must_queries.contains(var),
            is_fresh_query: false,
        }
    }

    pub(crate) fn join_in_place(&mut self, other: &Self) {
        join_origin_map(&mut self.vars, &other.vars);
        join_origin_map(&mut self.query_texts, &other.query_texts);
        self.escaped_lits.union_in_place(&other.escaped_lits);
        self.must_queries.retain(|v| other.must_queries.contains(v));
        self.unshared_queries.retain(|v| other.unshared_queries.contains(v));
        self.possibly_rebound.extend(other.possibly_rebound.iter().cloned());
        self.assigned_non_query.extend(other.assigned_non_query.iter().cloned());
        self.module_vars_rebound |= other.module_vars_rebound;
    }

    pub(crate) fn work_weight(&self) -> usize {
        let vars_w = self.vars.values().fold(0usize, |acc, v| acc.saturating_add(v.work_weight()));
        let qt_w =
            self.query_texts.values().fold(0usize, |acc, v| acc.saturating_add(v.work_weight()));
        vars_w
            .saturating_add(qt_w)
            .saturating_add(self.escaped_lits.word_len())
            .saturating_add(self.must_queries.len())
            .saturating_add(self.unshared_queries.len())
            .saturating_add(self.possibly_rebound.len())
            .saturating_add(self.assigned_non_query.len())
            .max(1)
    }
}

pub(crate) trait FlowDomain: Clone + PartialEq + Eq {
    fn join_in_place(&mut self, other: &Self);
    fn work_weight(&self) -> usize;
}

impl FlowDomain for OriginState {
    fn join_in_place(&mut self, other: &Self) {
        OriginState::join_in_place(self, other);
    }

    fn work_weight(&self) -> usize {
        OriginState::work_weight(self)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Reach<S = OriginState> {
    #[default]
    Unreached,
    Reached(Box<S>),
}

impl<S> Reach<S> {
    pub(crate) fn reached(state: S) -> Self {
        Self::Reached(Box::new(state))
    }
}

impl<S: FlowDomain> Reach<S> {
    pub(crate) fn join_in_place(&mut self, other: &Self) {
        match (self, other) {
            (_, Self::Unreached) => {}
            (slot @ Self::Unreached, Self::Reached(o)) => *slot = Self::Reached(o.clone()),
            (Self::Reached(s), Self::Reached(o)) => s.join_in_place(o),
        }
    }

    pub(crate) fn work_weight(&self) -> usize {
        match self {
            Self::Unreached => 1,
            Self::Reached(state) => state.work_weight(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FlowState<S = OriginState> {
    pub(crate) normal: Reach<S>,
    pub(crate) exceptional: Reach<S>,
    pub(crate) skipped: Reach<S>,
    pub(crate) const_branch: Option<bool>,
}

impl<S> Default for FlowState<S> {
    fn default() -> Self {
        Self {
            normal: Reach::Unreached,
            exceptional: Reach::Unreached,
            skipped: Reach::Unreached,
            const_branch: None,
        }
    }
}

impl<S> FlowState<S> {
    pub(crate) fn unreached() -> Self {
        Self::default()
    }

    pub(crate) fn entering(state: Reach<S>) -> Self {
        Self {
            normal: state,
            exceptional: Reach::Unreached,
            skipped: Reach::Unreached,
            const_branch: None,
        }
    }
}

impl<S: FlowDomain> Lattice for FlowState<S> {
    fn join(&self, other: &Self) -> Self {
        let mut result = self.clone();
        result.join_in_place(other);
        result
    }

    fn join_in_place(&mut self, other: &Self) {
        self.normal.join_in_place(&other.normal);
        self.exceptional.join_in_place(&other.exceptional);
        self.skipped.join_in_place(&other.skipped);
        if self.const_branch != other.const_branch {
            self.const_branch = None;
        }
    }

    fn work_weight(&self) -> usize {
        self.normal
            .work_weight()
            .saturating_add(self.exceptional.work_weight())
            .saturating_add(self.skipped.work_weight())
    }
}

pub(crate) fn transfer_flow_edge<S: FlowDomain>(
    edge_kind: cfg::CfgEdgeType,
    state: &FlowState<S>,
) -> FlowState<S> {
    match edge_kind {
        cfg::CfgEdgeType::Unexecutable => FlowState::unreached(),
        cfg::CfgEdgeType::Exception => FlowState::entering(state.exceptional.clone()),
        cfg::CfgEdgeType::TrueBranch if state.const_branch == Some(false) => FlowState::unreached(),
        cfg::CfgEdgeType::FalseBranch if state.const_branch == Some(true) => FlowState::unreached(),
        cfg::CfgEdgeType::FalseBranch if state.skipped != Reach::Unreached => {
            FlowState::entering(state.skipped.clone())
        }
        _ => FlowState::entering(state.normal.clone()),
    }
}

pub(crate) fn transfer_flow_preproc_edge<S>(
    preproc_choices: &FxHashMap<hir_def::LocalRange, bool>,
    condition: hir_def::LocalRange,
    taken: bool,
    state: &mut FlowState<S>,
) {
    if preproc_choices.get(&condition).is_some_and(|&active| active != taken) {
        *state = FlowState::unreached();
    }
}

#[derive(Default)]
pub(crate) struct FlowObservations {
    pub(crate) evaluated: BitSet,
    pub(crate) attested: BitSet,
    pub(crate) substituted: BitSet,
    pub(crate) escaped: BitSet,
    pub(crate) self_rewritten_lits: BitSet,
    pub(crate) unrewritten_escaped_lits: BitSet,
}

impl FlowObservations {
    pub(crate) fn mark_evaluated(&mut self, range: std::ops::Range<usize>) {
        for idx in range {
            self.evaluated.insert(idx);
        }
    }

    pub(crate) fn mark_attested(&mut self, set: &BitSet) {
        self.attested.union_in_place(set);
    }

    pub(crate) fn mark_substituted_one(&mut self, idx: usize) {
        self.substituted.insert(idx);
    }

    pub(crate) fn mark_self_rewritten(&mut self, set: &BitSet) {
        self.self_rewritten_lits.union_in_place(set);
    }

    pub(crate) fn escape(&mut self, set: &BitSet) {
        self.escaped.union_in_place(set);
    }

    pub(crate) fn escape_origin(&mut self, origin: &LitOrigin) {
        self.escaped.union_in_place(&origin.spans);
    }

    pub(crate) fn escape_whole_origin(&mut self, origin: &LitOrigin) {
        for lit_idx in origin.whole_lits.iter() {
            if !origin.rewritten_branch_lits.contains(lit_idx) {
                self.unrewritten_escaped_lits.insert(lit_idx);
            }
        }
    }

    pub(crate) fn escape_val(&mut self, val: &AbsVal) {
        self.escape_origin(&val.text);
        self.escape_origin(&val.query_text);
    }

    pub(crate) fn escape_whole_val(&mut self, val: &AbsVal) {
        self.escape_whole_origin(&val.text);
        self.escape_whole_origin(&val.query_text);
    }
}

#[derive(Default)]
pub(crate) struct ExcEdges {
    pub(crate) stmts: FxHashSet<StmtId>,
    pub(crate) exprs: FxHashSet<ExprId>,
    pub(crate) loop_vars: FxHashSet<BindingId>,
}

pub(crate) fn collect_exc_edges(cfg: &cfg::ControlFlowGraph) -> ExcEdges {
    let mut out = ExcEdges::default();
    for node_idx in cfg.reverse_postorder() {
        let has_exc = cfg.outgoing_edges(node_idx).any(|(_, edge)| *edge == CfgEdgeType::Exception);
        if has_exc {
            match cfg.vertex(node_idx) {
                Some(CfgVertex::BasicBlock(block)) => {
                    out.stmts.extend(block.statements().iter().copied());
                }
                Some(CfgVertex::Conditional(cond)) => {
                    out.exprs.insert(cond.condition);
                }
                Some(CfgVertex::WhileHeader(header)) => {
                    out.exprs.insert(header.condition);
                }
                Some(CfgVertex::LoopEntry(entry)) => {
                    out.exprs.extend(entry.roots().iter().copied());
                }
                Some(CfgVertex::ForHeader(header)) => {
                    out.loop_vars.insert(header.loop_var);
                }
                Some(CfgVertex::ForEachHeader(header)) => {
                    out.loop_vars.insert(header.loop_var);
                }
                _ => {}
            }
        }
    }
    out
}

/// Retires any surviving `passthrough` / `templated` span whose `(lit_idx, key_range)` was
/// already rewritten through a sibling span on the same diagnostic key, marking those siblings
/// substituted as well so different branches rewriting different spans of one key converge.
pub(crate) fn retire_rewritten_key_siblings(
    passthrough: &mut BitSet,
    templated: &mut BitSet,
    touched_keys: &[(usize, (u32, u32))],
    mut key_of: impl FnMut(usize) -> (usize, (u32, u32)),
    mut obs: Option<&mut FlowObservations>,
) {
    if touched_keys.is_empty() {
        return;
    }
    let mut kept_passthrough = BitSet::default();
    let mut kept_templated = BitSet::default();
    for item_idx in passthrough.iter() {
        if touched_keys.contains(&key_of(item_idx)) {
            if let Some(obs) = obs.as_deref_mut() {
                obs.mark_substituted_one(item_idx);
            }
        } else {
            kept_passthrough.insert(item_idx);
            if templated.contains(item_idx) {
                kept_templated.insert(item_idx);
            }
        }
    }
    *passthrough = kept_passthrough;
    *templated = kept_templated;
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
            let overlaps = |hay: &str, range_s: usize, range_e: usize| {
                hay.match_indices(needle)
                    .any(|(pos, _)| pos < range_e && pos + needle.len() > range_s)
            };
            if let Some(before) = src_const {
                if before == query_text {
                    return overlaps(query_text, m_s, m_e);
                }
                if let Some(base) = before.find(query_text) {
                    return overlaps(before, base + m_s, base + m_e);
                }
                if let Some((s, e)) = find_span_in_before(before, query_text, m_s, span_slice) {
                    return overlaps(before, s, e);
                }
            }
            overlaps(query_text, m_s, m_e)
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

pub(crate) fn const_bool_expr(body: &Body, expr: ExprIdx) -> Option<bool> {
    match body.expr_idx(expr) {
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::UnaryOp { op: hir_def::hir::UnaryOp::Not, expr } => {
            const_bool_expr(body, *expr).map(|b| !b)
        }
        Expr::BinaryOp { op: BinaryOp::And, lhs, rhs } => match const_bool_expr(body, *lhs) {
            Some(false) => Some(false),
            Some(true) => const_bool_expr(body, *rhs),
            None => None,
        },
        Expr::BinaryOp { op: BinaryOp::Or, lhs, rhs } => match const_bool_expr(body, *lhs) {
            Some(true) => Some(true),
            Some(false) => const_bool_expr(body, *rhs),
            None => None,
        },
        _ => None,
    }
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

fn join_origin_map(dst: &mut FxHashMap<String, LitOrigin>, src: &FxHashMap<String, LitOrigin>) {
    dst.retain(|var, existing| {
        if !src.contains_key(var) {
            existing.const_str = None;
            existing.must_string = false;
        }
        existing.has_facts()
    });
    for (var, val) in src {
        if let Some(existing) = dst.get_mut(var) {
            existing.union_in_place(val);
            if !existing.has_facts() {
                dst.remove(var);
            }
        } else {
            let mut merged = val.clone();
            merged.const_str = None;
            merged.must_string = false;
            if merged.has_facts() {
                dst.insert(var.clone(), merged);
            }
        }
    }
}

pub(crate) fn is_trivial_non_raising_stmt(body: &Body, stmt: StmtIdx) -> bool {
    let Stmt::Assign { target, value } = body.stmt_idx(stmt) else {
        return false;
    };
    matches!(body.expr_idx(*target), Expr::Path(_))
        && matches!(body.expr_idx(*value), Expr::Literal(_) | Expr::Path(_))
}

pub(crate) fn query_constructor_args(
    db: &dyn HirDatabase,
    infer: &InferOwnerResult,
    body: &Body,
    expr: ExprIdx,
) -> Option<(Option<ExprIdx>, Vec<ExprIdx>)> {
    let Expr::New { type_name, args } = body.expr_idx(expr) else {
        return None;
    };
    if let Some(name) = type_name {
        if !is_any_of(name, &["Запрос", "Query"]) {
            return None;
        }
        return Some((args.first().copied(), args.iter().skip(1).copied().collect()));
    }
    let is_named_query = args.first().is_some_and(|&first| {
        matches!(
            body.expr_idx(first),
            Expr::Literal(Literal::String(type_str))
                if stdx::case::eq_ignore_case(type_str.trim(), "запрос")
                    || stdx::case::eq_ignore_case(type_str.trim(), "query")
        )
    });
    let is_typed_query = is_named_query
        || infer.type_id_of_expr(ExprId::from_idx(expr)).is_some_and(|ty| is_query_type_id(db, ty));
    if !is_typed_query {
        return None;
    }
    if let Some(&second) = args.get(1) {
        if let Expr::Array(items) = body.expr_idx(second) {
            let mut other_args = Vec::with_capacity(args.len() + items.len());
            other_args.push(args[0]);
            other_args.extend(items.iter().skip(1).copied());
            other_args.extend(args.iter().skip(2).copied());
            return Some((items.first().copied(), other_args));
        }
        if is_named_query {
            return Some((Some(second), args.iter().skip(2).copied().collect()));
        }
    }
    Some((None, args.to_vec()))
}

pub(crate) fn is_query_type_id(db: &dyn HirDatabase, ty: TypeId) -> bool {
    if projection_of_query_receiver_id(db, ty).is_some() {
        return true;
    }
    if let TypeKind::Union(arms) = db.lookup_type(ty) {
        return !arms.is_empty()
            && arms.iter().all(|&arm| projection_of_query_receiver_id(db, arm).is_some());
    }
    false
}
