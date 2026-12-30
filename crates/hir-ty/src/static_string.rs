//! Statically proven string and `НСтр`/`NStr` values within one body.
//!
//! Resolves string literals, constant `+` concatenations, platform `НСтр`/`NStr`
//! calls, and private local variables proven through executable reaching
//! definitions, [`crate::possible_writes`], and `text_flow.local_writes`.

use std::sync::Arc;

use dataflow::reaching_defs::{
    DefSite, ReachingDefsResult, StatementReadIndex, WriteEventKind, WriteId,
};
use hir_def::body::events::hir_suppressed;
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, Literal, Stmt};
use hir_def::{ExprId, IdConversion, StmtId};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{eq_ignore_case, CaseExt};

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{
    argument_passing_in_binding_for_db, BareNameOrigin, CallArgBinding, InferOwnerResult, TextFlow,
};
use crate::possible_writes::{self, argument_rebinding, Rebinding};
use bsl_types::kind::TypeId;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CallShadowFacts {
    user_call_callees: FxHashSet<ExprId>,
    nonlocal_value_reads: FxHashSet<ExprId>,
}

impl CallShadowFacts {
    pub(crate) fn collect(
        user_call_targets: &FxHashMap<ExprId, Vec<hir_def::MethodId>>,
        bare_name_resolutions: &FxHashMap<ExprId, (BareNameOrigin, TypeId)>,
    ) -> Self {
        let user_call_callees = user_call_targets.keys().copied().collect();
        let nonlocal_value_reads = bare_name_resolutions
            .iter()
            .filter_map(|(&expr_id, &(origin, _))| {
                matches!(
                    origin,
                    BareNameOrigin::GlobalExport
                        | BareNameOrigin::FormMember
                        | BareNameOrigin::ObjectMember
                )
                .then_some(expr_id)
            })
            .collect();
        Self { user_call_callees, nonlocal_value_reads }
    }

    pub(crate) fn estimated_heap(&self) -> usize {
        stdx::heap::map_table_bytes::<ExprId, ()>(self.user_call_callees.len())
            + stdx::heap::map_table_bytes::<ExprId, ()>(self.nonlocal_value_reads.len())
    }
}

impl TextFlow {
    pub(crate) fn estimated_heap(&self) -> usize {
        stdx::heap::vec_bytes::<intern::NormName>(self.torn_exports.len())
            + stdx::heap::map_table_bytes::<ExprId, ()>(self.local_writes.len())
            + stdx::heap::map_table_bytes::<ExprId, ()>(self.visible_export_writes.len())
            + self.shadow_facts.estimated_heap()
    }
}

pub(crate) fn result_extras_heap(
    text_flow: &TextFlow,
    notify_envs: usize,
    notify_res: usize,
    notify_indet: usize,
    query_facts_bytes: usize,
) -> usize {
    text_flow.estimated_heap()
        + stdx::heap::map_table_bytes::<ExprId, crate::infer::NotifyConstructorEnvironment>(
            notify_envs,
        )
        + stdx::heap::map_table_bytes::<ExprId, (BareNameOrigin, TypeId)>(notify_res)
        + stdx::heap::map_table_bytes::<ExprId, ()>(notify_indet)
        + query_facts_bytes
}

impl InferOwnerResult {
    pub fn is_user_call(&self, callee: ExprId) -> bool {
        self.text_flow().shadow_facts.user_call_callees.contains(&callee)
    }

    pub fn is_nonlocal_value_read(&self, expr: ExprId) -> bool {
        self.text_flow().shadow_facts.nonlocal_value_reads.contains(&expr)
    }

    pub fn is_local_write(&self, target: ExprId) -> bool {
        self.text_flow().local_writes.contains(&target)
    }

    pub fn is_visible_export_write(&self, target: ExprId) -> bool {
        self.text_flow().visible_export_writes.contains(&target)
    }
}

const MAX_RESOLVE_DEPTH: u32 = 32;
const MAX_RESOLVE_STEPS: usize = 256;
const MAX_RESOLVED_BYTES: usize = 16 * 1024;
const REACHING_DEFS_WORK_BUDGET: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticStringValue {
    Literal(String),
    Multilingual(Vec<(String, String)>),
}

/// Language entries of an `НСтр` literal as `(lowercased key, value)`. The value is `None`
/// when the quoted text is never closed or its closing quote is not followed by `;` or the
/// end of the text (`ru='' на '` - the platform's reading of that is unclear). Unlike a
/// token-based key scan, this steps over each quoted value so text inside a value is never
/// read as a key.
pub fn extract_language_entries(text: &str) -> Vec<(String, Option<String>)> {
    let mut entries = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        if !(chars[i].is_alphabetic() || chars[i] == '_') {
            i += 1;
            continue;
        }
        let start = i;
        while i < len && (chars[i].is_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        let ident: String = chars[start..i].iter().collect();

        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len || chars[i] != '=' {
            continue;
        }
        i += 1;
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len || (chars[i] != '\'' && chars[i] != '"') {
            continue;
        }

        let quote = chars[i];
        i += 1;
        let mut value = String::new();
        let mut closed = false;
        while i < len {
            if chars[i] == quote {
                if i + 1 < len && chars[i + 1] == quote {
                    value.push(quote);
                    i += 2;
                    continue;
                }
                closed = true;
                i += 1;
                break;
            }
            value.push(chars[i]);
            i += 1;
        }
        let mut rest = i;
        while rest < len && chars[rest].is_whitespace() {
            rest += 1;
        }
        let clean_end = rest >= len || chars[rest] == ';';
        entries.push((ident.fold_lower(), (closed && clean_end).then_some(value)));
    }

    entries
}

pub fn resolve_static_strings(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    exprs: &[ExprId],
) -> FxHashMap<ExprId, StaticStringValue> {
    if exprs.is_empty() {
        return FxHashMap::default();
    }

    let body = flow.body();
    let needs_flow = exprs.iter().any(|&expr| contains_variable_ref(body, expr, 0));
    let reaching_defs = if needs_flow && !hir_suppressed(body) {
        let mut remaining = REACHING_DEFS_WORK_BUDGET;
        flow.executable_reaching_defs_with_work(db, &mut |work| {
            if work <= remaining {
                remaining -= work;
                true
            } else {
                false
            }
        })
    } else {
        None
    };

    let (enclosing, read_index, arg_to_binding) = if let Some(defs) = reaching_defs.as_ref() {
        let mut arg_map = FxHashMap::default();
        for binding in infer.call_arg_bindings() {
            for (pos, &arg) in binding.args.iter().enumerate() {
                arg_map.entry(arg).or_insert((binding, pos));
            }
        }
        (
            Some(body.build_enclosing_stmt_index()),
            Some(StatementReadIndex::new(Arc::clone(defs))),
            arg_map,
        )
    } else {
        (None, None, FxHashMap::default())
    };

    let mut resolver = Resolver {
        db,
        body,
        infer,
        reaching_defs,
        enclosing,
        read_index,
        arg_to_binding,
        may_write_cache: FxHashMap::default(),
        stmt_cache: FxHashMap::default(),
        visiting: FxHashSet::default(),
        steps: 0,
    };

    let mut out = FxHashMap::default();
    for &expr in exprs {
        resolver.steps = 0;
        let mut budget_hit = false;
        if let Some(value) = resolver.resolve_expr(expr, 0, &mut budget_hit) {
            out.insert(expr, value);
        }
    }
    out
}

fn is_nstr_name(name: &str) -> bool {
    eq_ignore_case(name, "НСтр") || eq_ignore_case(name, "NStr")
}

fn contains_variable_ref(body: &Body, expr_id: ExprId, depth: u32) -> bool {
    if depth > MAX_RESOLVE_DEPTH {
        return false;
    }
    match body.expr(expr_id) {
        Expr::Path(_) => true,
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
            contains_variable_ref(body, ExprId::from_idx(*lhs), depth + 1)
                || contains_variable_ref(body, ExprId::from_idx(*rhs), depth + 1)
        }
        Expr::Call { callee, args } => {
            matches!(body.expr(ExprId::from_idx(*callee)), Expr::Path(name) if is_nstr_name(name.as_str()))
                && args
                    .iter()
                    .take(2)
                    .any(|&arg| contains_variable_ref(body, ExprId::from_idx(arg), depth + 1))
        }
        _ => false,
    }
}

struct Resolver<'a> {
    db: &'a dyn HirDatabase,
    body: &'a Body,
    infer: &'a InferOwnerResult,
    reaching_defs: Option<Arc<ReachingDefsResult>>,
    enclosing: Option<Box<[Option<StmtId>]>>,
    read_index: Option<StatementReadIndex>,
    arg_to_binding: FxHashMap<ExprId, (&'a CallArgBinding, usize)>,
    may_write_cache: FxHashMap<WriteId, Rebinding>,
    stmt_cache: FxHashMap<StmtId, Option<StaticStringValue>>,
    visiting: FxHashSet<StmtId>,
    steps: usize,
}

impl<'a> Resolver<'a> {
    fn resolve_expr(
        &mut self,
        expr_id: ExprId,
        depth: u32,
        budget_hit: &mut bool,
    ) -> Option<StaticStringValue> {
        if depth > MAX_RESOLVE_DEPTH || self.steps >= MAX_RESOLVE_STEPS {
            *budget_hit = true;
            return None;
        }
        self.steps += 1;

        match self.body.expr(expr_id) {
            Expr::Literal(Literal::String(s)) => {
                (s.len() <= MAX_RESOLVED_BYTES).then(|| StaticStringValue::Literal(s.clone()))
            }

            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
                let StaticStringValue::Literal(mut left) =
                    self.resolve_expr(ExprId::from_idx(*lhs), depth + 1, budget_hit)?
                else {
                    return None;
                };
                let StaticStringValue::Literal(right) =
                    self.resolve_expr(ExprId::from_idx(*rhs), depth + 1, budget_hit)?
                else {
                    return None;
                };
                if left.len().saturating_add(right.len()) > MAX_RESOLVED_BYTES {
                    return None;
                }
                left.push_str(&right);
                Some(StaticStringValue::Literal(left))
            }

            Expr::Call { callee, args } => {
                let callee_id = ExprId::from_idx(*callee);
                let Expr::Path(name) = self.body.expr(callee_id) else {
                    return None;
                };
                if !is_nstr_name(name.as_str()) || self.infer.is_user_call(callee_id) {
                    return None;
                }
                let &first_arg = args.first()?;
                let StaticStringValue::Literal(raw) =
                    self.resolve_expr(ExprId::from_idx(first_arg), depth + 1, budget_hit)?
                else {
                    return None;
                };

                let entries = extract_language_entries(&raw);
                if entries.is_empty() {
                    return None;
                }
                let mut branches = Vec::with_capacity(entries.len());
                for (lang, value) in entries {
                    branches.push((lang, value?));
                }

                // When an explicit second argument (language selector) is supplied, it must
                // resolve to a concrete string; normalize the selected branch to `Literal` so
                // branches with identical selected translations merge cleanly.
                match args.get(1) {
                    Some(&lang_arg)
                        if !matches!(self.body.expr(ExprId::from_idx(lang_arg)), Expr::Missing) =>
                    {
                        let StaticStringValue::Literal(selected) =
                            self.resolve_expr(ExprId::from_idx(lang_arg), depth + 1, budget_hit)?
                        else {
                            return None;
                        };
                        let selected_lower = selected.trim().fold_lower();
                        let mut matched: Option<String> = None;
                        for (lang, value) in branches {
                            if lang != selected_lower {
                                continue;
                            }
                            match &matched {
                                None => matched = Some(value),
                                Some(prev) if prev == &value => {}
                                Some(_) => return None,
                            }
                        }
                        matched.map(StaticStringValue::Literal)
                    }
                    _ => Some(StaticStringValue::Multilingual(branches)),
                }
            }

            Expr::Path(var_name) => {
                let reaching_defs = Arc::clone(self.reaching_defs.as_ref()?);
                let stmt_id =
                    (*self.enclosing.as_deref()?.get(u32::from(expr_id.into_raw()) as usize)?)?;
                let defs = possible_writes::defs_reaching_read_with_index(
                    self.body,
                    &reaching_defs,
                    var_name.as_str(),
                    expr_id,
                    stmt_id,
                    self.read_index.as_ref(),
                )?;
                if defs.is_empty() {
                    return None;
                }

                let mut unique: Option<StaticStringValue> = None;
                for def in defs {
                    match def.def_site {
                        DefSite::MayWrite(write_id) => {
                            if self.may_write_rebinding(&reaching_defs, write_id)
                                != Rebinding::Cannot
                            {
                                return None;
                            }
                        }
                        DefSite::Assignment(assign_raw_idx) => {
                            let assign_stmt_id = StmtId::from_raw(assign_raw_idx);
                            let resolved =
                                self.resolve_assignment(assign_stmt_id, depth + 1, budget_hit)?;
                            match &unique {
                                None => unique = Some(resolved),
                                Some(prev) if prev == &resolved => {}
                                Some(_) => return None,
                            }
                        }
                        _ => return None,
                    }
                }
                unique
            }

            _ => None,
        }
    }

    fn may_write_rebinding(
        &mut self,
        reaching_defs: &ReachingDefsResult,
        write_id: WriteId,
    ) -> Rebinding {
        if let Some(&cached) = self.may_write_cache.get(&write_id) {
            return cached;
        }

        let rebinding = match reaching_defs.write(write_id).map(|w| w.kind) {
            Some(WriteEventKind::Argument { call, arg, .. }) => match self.body.expr(call) {
                Expr::New { .. } => Rebinding::Cannot,
                // Only bare calls have no receiver variable whose flow-typed binding might
                // reflect just one branch (`Писатель` vs `Читатель`). Qualified/method calls
                // stay `Unattested` unless full receiver-path attestation is proved.
                Expr::Call { callee, .. }
                    if matches!(self.body.expr(ExprId::from_idx(*callee)), Expr::Path(_)) =>
                {
                    self.arg_to_binding
                        .get(&arg)
                        .map(|&(binding, pos)| {
                            argument_rebinding(argument_passing_in_binding_for_db(
                                self.db, binding, pos,
                            ))
                        })
                        .unwrap_or(Rebinding::Unattested)
                }
                _ => Rebinding::Unattested,
            },
            Some(WriteEventKind::Execute) => Rebinding::Certain,
            None => Rebinding::Unattested,
        };

        self.may_write_cache.insert(write_id, rebinding);
        rebinding
    }

    fn resolve_assignment(
        &mut self,
        assign_stmt_id: StmtId,
        depth: u32,
        budget_hit: &mut bool,
    ) -> Option<StaticStringValue> {
        if depth > MAX_RESOLVE_DEPTH || self.steps >= MAX_RESOLVE_STEPS {
            *budget_hit = true;
            return None;
        }
        if let Some(cached) = self.stmt_cache.get(&assign_stmt_id) {
            return cached.clone();
        }
        if !self.visiting.insert(assign_stmt_id) {
            return None;
        }

        let mut local_budget_hit = false;
        let resolved = match self.body.stmt(assign_stmt_id) {
            Stmt::Assign { target, value } => {
                let target_id = ExprId::from_idx(*target);
                if matches!(self.body.expr(target_id), Expr::Path(_))
                    && self.infer.is_local_write(target_id)
                {
                    self.resolve_expr(ExprId::from_idx(*value), depth, &mut local_budget_hit)
                } else {
                    None
                }
            }
            _ => None,
        };

        self.visiting.remove(&assign_stmt_id);
        if local_budget_hit {
            *budget_hit = true;
        } else {
            self.stmt_cache.insert(assign_stmt_id, resolved.clone());
        }
        resolved
    }
}
