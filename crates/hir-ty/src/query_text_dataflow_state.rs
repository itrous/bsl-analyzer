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
use crate::query_text_dataflow::MAX_CONST_STR_BYTES;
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

    pub(crate) fn intersect_in_place(&mut self, other: &Self) {
        let (mut i, mut j, mut write) = (0, 0, 0);
        while i < self.0.len() && j < other.0.len() {
            let (wa, ba) = self.0[i];
            let (wb, bb) = other.0[j];
            if wa < wb {
                i += 1;
            } else if wb < wa {
                j += 1;
            } else {
                let bits = ba & bb;
                if bits != 0 {
                    self.0[write] = (wa, bits);
                    write += 1;
                }
                i += 1;
                j += 1;
            }
        }
        self.0.truncate(write);
    }

    pub(crate) fn retain(&mut self, mut keep: impl FnMut(usize) -> bool) {
        self.0.retain_mut(|&mut (word, ref mut bits)| {
            let mut rem = *bits;
            let mut kept = 0u64;
            while rem != 0 {
                let tz = rem.trailing_zeros() as usize;
                let mask = 1u64 << tz;
                rem &= rem - 1;
                if keep((word as usize) * 64 + tz) {
                    kept |= mask;
                }
            }
            *bits = kept;
            kept != 0
        });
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

/// Flow-sensitive facts about a string literal holding an SDBL query in a single body
/// (method, module code, or spliced extension body).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryLiteralFlowFacts {
    /// Whether the literal is rewritten in-place from its holder before the original text is
    /// executed or escapes (`СтрЗаменить`, `СтрШаблон`, non-empty concatenation, or a helper call
    /// reading the holder back into the same holder).
    pub rewritten_anywhere: bool,
    /// Whether the literal is modified (`СтрЗаменить`, `СтрШаблон`, non-empty concatenation, or a
    /// helper call) before reaching a `Запрос` / `Query` text, return value, or call, with no
    /// unmodified copy executing or escaping.
    pub modified_before_use: bool,
    /// Sorted `key_range` spans in this literal that reach a `Запрос` / `Query` constructor or
    /// `<q>.Текст` / `<q>.Text` assignment.
    pub attested_ranges: Box<[(u32, u32)]>,
    /// Sorted `key_range` spans in this literal whose `match_range` flows through at least one
    /// matching `СтрЗаменить` or `СтрШаблон` substitution within this body with no unmodified
    /// copy escaping on any reachable path.
    pub rewritten_ranges: Box<[(u32, u32)]>,
}

impl QueryLiteralFlowFacts {
    pub fn is_range_attested(&self, start: u32, end: u32) -> bool {
        self.attested_ranges.binary_search(&(start, end)).is_ok()
    }

    pub fn is_range_rewritten(&self, start: u32, end: u32) -> bool {
        self.rewritten_ranges.binary_search(&(start, end)).is_ok()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LitOrigin {
    pub(crate) spans: BitSet,
    pub(crate) templated: BitSet,
    pub(crate) whole_lits: BitSet,
    pub(crate) modified_lits: BitSet,
    pub(crate) non_verbatim_lits: BitSet,
    pub(crate) rewritten_branch_lits: BitSet,
    pub(crate) const_str: Option<Arc<str>>,
    pub(crate) must_string: bool,
    pub(crate) may_be_empty: bool,
}

impl LitOrigin {
    pub(crate) fn const_only(text: &str) -> Self {
        let const_str = (text.len() <= MAX_CONST_STR_BYTES).then(|| Arc::from(text));
        Self {
            spans: BitSet::default(),
            templated: BitSet::default(),
            whole_lits: BitSet::default(),
            modified_lits: BitSet::default(),
            non_verbatim_lits: BitSet::default(),
            rewritten_branch_lits: BitSet::default(),
            const_str,
            must_string: true,
            may_be_empty: text.is_empty(),
        }
    }

    pub(crate) fn is_verbatim_lit(&self, lit_idx: usize) -> bool {
        self.whole_lits.contains(lit_idx)
            && !self.modified_lits.contains(lit_idx)
            && !self.non_verbatim_lits.contains(lit_idx)
    }

    pub(crate) fn strip_for_invalidation(&mut self) -> bool {
        self.spans = BitSet::default();
        self.templated = BitSet::default();
        self.modified_lits = BitSet::default();
        self.non_verbatim_lits = BitSet::default();
        self.const_str = None;
        self.must_string = false;
        self.may_be_empty = false;
        !self.whole_lits.is_empty()
    }

    pub(crate) fn has_origin_facts(&self) -> bool {
        !self.spans.is_empty()
            || !self.whole_lits.is_empty()
            || !self.modified_lits.is_empty()
            || !self.rewritten_branch_lits.is_empty()
    }

    pub(crate) fn has_facts(&self) -> bool {
        self.has_origin_facts() || self.const_str.is_some() || self.may_be_empty
    }

    pub(crate) fn work_weight(&self) -> usize {
        1usize
            .saturating_add(self.spans.word_len())
            .saturating_add(self.templated.word_len())
            .saturating_add(self.whole_lits.word_len())
            .saturating_add(self.modified_lits.word_len())
            .saturating_add(self.non_verbatim_lits.word_len())
            .saturating_add(self.rewritten_branch_lits.word_len())
            .saturating_add(usize::from(self.const_str.is_some()))
            .saturating_add(usize::from(self.may_be_empty))
    }

    pub(crate) fn union_in_place(&mut self, other: &Self) {
        self.spans.union_in_place(&other.spans);
        self.templated.union_in_place(&other.templated);
        self.whole_lits.union_in_place(&other.whole_lits);
        self.modified_lits.union_in_place(&other.modified_lits);
        self.non_verbatim_lits.union_in_place(&other.non_verbatim_lits);
        self.rewritten_branch_lits.union_in_place(&other.rewritten_branch_lits);
        if self.const_str != other.const_str {
            self.const_str = None;
        }
        self.must_string &= other.must_string;
        self.may_be_empty |= other.may_be_empty;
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

pub(crate) enum OwnedAssignTarget {
    Var(String),
    QueryText(String),
}

impl OwnedAssignTarget {
    pub(crate) fn as_ref(&self) -> AssignTarget<'_> {
        match self {
            Self::Var(v) => AssignTarget::Var(v.as_str()),
            Self::QueryText(v) => AssignTarget::QueryText(v.as_str()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AssignTarget<'a> {
    Var(&'a str),
    QueryText(&'a str),
}

impl<'a> AssignTarget<'a> {
    pub(crate) fn var(self) -> &'a str {
        match self {
            Self::Var(v) | Self::QueryText(v) => v,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct AssignRewriteCtx<'a> {
    pub(crate) target: Option<AssignTarget<'a>>,
    pub(crate) flow_lits: Option<&'a BitSet>,
    pub(crate) byref_target: Option<AssignTarget<'a>>,
}

impl AssignRewriteCtx<'_> {
    pub(crate) fn without_flow(self) -> Self {
        Self { target: self.target, flow_lits: None, byref_target: self.byref_target }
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
    pub(crate) modified_used_lits: BitSet,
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

    pub(crate) fn mark_modified_used(&mut self, set: &BitSet) {
        self.modified_used_lits.union_in_place(set);
    }

    pub(crate) fn escape(&mut self, set: &BitSet) {
        self.escaped.union_in_place(set);
    }

    pub(crate) fn escape_origin(&mut self, origin: &LitOrigin) {
        self.escaped.union_in_place(&origin.spans);
    }

    pub(crate) fn escape_whole_origin(&mut self, origin: &LitOrigin) {
        self.modified_used_lits.union_in_place(&origin.modified_lits);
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

/// Marks every index whose `(lit_idx, key_range)` appears more than once in `items`.
pub(crate) fn collect_shared_key_items(
    len: usize,
    mut key_of: impl FnMut(usize) -> (usize, (u32, u32)),
) -> BitSet {
    let mut first_seen: FxHashMap<(usize, (u32, u32)), usize> = FxHashMap::default();
    let mut shared = BitSet::default();
    for idx in 0..len {
        let key = key_of(idx);
        if let Some(&first_idx) = first_seen.get(&key) {
            shared.insert(first_idx);
            shared.insert(idx);
        } else {
            first_seen.insert(key, idx);
        }
    }
    shared
}

/// Retires any surviving `passthrough` / `templated` span whose `(lit_idx, key_range)` was
/// already rewritten through a sibling span on the same diagnostic key, marking those siblings
/// substituted as well so different branches rewriting different spans of one key converge.
pub(crate) fn retire_rewritten_key_siblings(
    passthrough: &mut BitSet,
    templated: &mut BitSet,
    touched_keys: &FxHashSet<(usize, (u32, u32))>,
    mut key_of: impl FnMut(usize) -> (usize, (u32, u32)),
    mut obs: Option<&mut FlowObservations>,
) {
    if touched_keys.is_empty() {
        return;
    }
    passthrough.retain(|item_idx| {
        if touched_keys.contains(&key_of(item_idx)) {
            if let Some(obs) = obs.as_deref_mut() {
                obs.mark_substituted_one(item_idx);
            }
            false
        } else {
            true
        }
    });
    templated.intersect_in_place(passthrough);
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
