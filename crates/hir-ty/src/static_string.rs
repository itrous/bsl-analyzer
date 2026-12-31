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
    platform_global_reads: FxHashSet<ExprId>,
}

impl CallShadowFacts {
    pub(crate) fn collect(
        user_call_targets: &FxHashMap<ExprId, Vec<hir_def::MethodId>>,
        bare_name_resolutions: &FxHashMap<ExprId, (BareNameOrigin, TypeId)>,
    ) -> Self {
        let user_call_callees = user_call_targets.keys().copied().collect();
        let mut nonlocal_value_reads = FxHashSet::default();
        let mut platform_global_reads = FxHashSet::default();
        for (&expr_id, &(origin, _)) in bare_name_resolutions {
            match origin {
                BareNameOrigin::GlobalExport
                | BareNameOrigin::FormMember
                | BareNameOrigin::ObjectMember => {
                    nonlocal_value_reads.insert(expr_id);
                }
                BareNameOrigin::PlatformProperty | BareNameOrigin::PlatformSystemEnum => {
                    platform_global_reads.insert(expr_id);
                }
                _ => {}
            }
        }
        Self { user_call_callees, nonlocal_value_reads, platform_global_reads }
    }

    pub(crate) fn estimated_heap(&self) -> usize {
        stdx::heap::map_table_bytes::<ExprId, ()>(self.user_call_callees.len())
            + stdx::heap::map_table_bytes::<ExprId, ()>(self.nonlocal_value_reads.len())
            + stdx::heap::map_table_bytes::<ExprId, ()>(self.platform_global_reads.len())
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

    pub fn is_platform_global_read(&self, expr: ExprId) -> bool {
        self.text_flow().shadow_facts.platform_global_reads.contains(&expr)
    }

    pub fn is_local_write(&self, target: ExprId) -> bool {
        self.text_flow().local_writes.contains(&target)
    }

    pub fn is_visible_export_write(&self, target: ExprId) -> bool {
        self.text_flow().visible_export_writes.contains(&target)
    }
}

const MAX_RESOLVE_DEPTH: u32 = 32;
const MAX_RESOLVE_STEPS: usize = 1024;
const MAX_RESOLVED_BYTES: usize = 16 * 1024;
const MAX_MULTILINGUAL_BYTES: usize = 128 * 1024;
const REACHING_DEFS_WORK_BUDGET: usize = 200_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticStringValue {
    Literal(String),
    /// Exhaustive multilingual branches: every non-empty runtime branch is listed.
    Multilingual(Vec<(String, String)>),
    /// Partial subset of known multilingual branches (e.g. common-language intersection
    /// of two `НСтр`/`NStr` calls with different language sets): valid for existential
    /// checks (`any` known branch is invalid), not exhaustive for universal checks (`all`).
    PartialMultilingual(Vec<(String, String)>),
    /// Standalone `НСтр`/`NStr` with a non-constant 2nd argument (language selector):
    /// at runtime the call yields one of these entries or `""` if unmatched.
    MultilingualDynamicLang(Vec<(String, String)>),
}

impl StaticStringValue {
    fn total_bytes(&self) -> usize {
        match self {
            StaticStringValue::Literal(s) => s.len(),
            StaticStringValue::Multilingual(entries)
            | StaticStringValue::PartialMultilingual(entries)
            | StaticStringValue::MultilingualDynamicLang(entries) => {
                entries.iter().map(|(_, v)| v.len()).sum()
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ResolvedValue {
    value: StaticStringValue,
    /// Bytes in `value` contributed by variable expansion (`Expr::Path`). Kept separate
    /// from inline literal bytes so a short variable selector never caps an adjacent
    /// large inline literal while exponential variable doubling stays bounded.
    var_bytes: usize,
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
        assignment_depth: 0,
    };

    let mut out = FxHashMap::default();
    for &expr in exprs {
        resolver.steps = 0;
        let mut budget_hit = false;
        if let Some(resolved) = resolver.resolve_expr(expr, 0, &mut budget_hit) {
            out.insert(expr, resolved.value);
        }
    }
    out
}

fn is_nstr_name(name: &str) -> bool {
    eq_ignore_case(name, "НСтр") || eq_ignore_case(name, "NStr")
}

fn is_symbols_name(name: &str) -> bool {
    eq_ignore_case(name, "Символы") || eq_ignore_case(name, "Chars")
}

fn constant_char_field(field: &str) -> Option<&'static str> {
    match field.fold_lower().as_str() {
        "пс" | "lf" => Some("\n"),
        "вк" | "cr" => Some("\r"),
        "таб" | "tab" => Some("\t"),
        "нпп" | "nbsp" => Some("\u{00A0}"),
        "втаб" | "vtab" => Some("\u{000B}"),
        "пф" | "ff" => Some("\u{000C}"),
        _ => None,
    }
}

fn contains_variable_ref(body: &Body, expr_id: ExprId, depth: u32) -> bool {
    if depth > MAX_RESOLVE_DEPTH {
        return false;
    }
    let mut stack = vec![expr_id];
    while let Some(current) = stack.pop() {
        match body.expr(current) {
            Expr::Path(_) => return true,
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } => {
                stack.push(ExprId::from_idx(*rhs));
                stack.push(ExprId::from_idx(*lhs));
            }
            Expr::Call { callee, args }
                if matches!(body.expr(ExprId::from_idx(*callee)), Expr::Path(name) if is_nstr_name(name.as_str()))
                    && args.iter().take(2).any(|&arg| {
                        contains_variable_ref(body, ExprId::from_idx(arg), depth + 1)
                    }) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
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
    stmt_cache: FxHashMap<StmtId, Option<ResolvedValue>>,
    visiting: FxHashSet<StmtId>,
    steps: usize,
    assignment_depth: u32,
}

impl<'a> Resolver<'a> {
    fn resolve_expr(
        &mut self,
        expr_id: ExprId,
        depth: u32,
        budget_hit: &mut bool,
    ) -> Option<ResolvedValue> {
        if depth > MAX_RESOLVE_DEPTH || self.steps >= MAX_RESOLVE_STEPS {
            *budget_hit = true;
            return None;
        }
        self.steps += 1;

        match self.body.expr(expr_id) {
            Expr::Literal(Literal::String(s)) => {
                (self.assignment_depth == 0 || s.len() <= MAX_RESOLVED_BYTES).then(|| {
                    ResolvedValue { value: StaticStringValue::Literal(s.clone()), var_bytes: 0 }
                })
            }

            Expr::Field { base, field } => {
                let base_id = ExprId::from_idx(*base);
                let Expr::Path(base_name) = self.body.expr(base_id) else {
                    return None;
                };
                if !is_symbols_name(base_name.as_str())
                    || !self.infer.is_platform_global_read(base_id)
                {
                    return None;
                }
                constant_char_field(field.as_str()).map(|s| ResolvedValue {
                    value: StaticStringValue::Literal(s.to_string()),
                    var_bytes: 0,
                })
            }

            Expr::BinaryOp { op: BinaryOp::Add, .. } => {
                let mut stack = vec![expr_id];
                let mut acc: Option<ResolvedValue> = None;
                while let Some(current) = stack.pop() {
                    if let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = self.body.expr(current)
                    {
                        stack.push(ExprId::from_idx(*rhs));
                        stack.push(ExprId::from_idx(*lhs));
                        continue;
                    }
                    let piece = self.resolve_expr(current, depth + 1, budget_hit)?;
                    acc = match acc {
                        None => Some(piece),
                        Some(prev) => Some(self.concat_values(prev, piece)?),
                    };
                }
                acc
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
                let ResolvedValue { value: StaticStringValue::Literal(raw), var_bytes } =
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

                // When an explicit second argument (language selector) is supplied:
                // - a constant non-empty string selects its unique translation as `Literal`;
                // - an empty string means the current user locale (`Multilingual`);
                // - a dynamic expression yields `MultilingualDynamicLang`.
                match args.get(1) {
                    Some(&lang_arg)
                        if !matches!(self.body.expr(ExprId::from_idx(lang_arg)), Expr::Missing) =>
                    {
                        if let Some(ResolvedValue {
                            value: StaticStringValue::Literal(selected),
                            ..
                        }) = self.resolve_expr(ExprId::from_idx(lang_arg), depth + 1, budget_hit)
                        {
                            let selected_lower = selected.trim().fold_lower();
                            if selected_lower.is_empty() {
                                return Some(ResolvedValue {
                                    value: StaticStringValue::Multilingual(branches),
                                    var_bytes,
                                });
                            }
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
                            matched.map(|text| ResolvedValue {
                                var_bytes: var_bytes.min(text.len()),
                                value: StaticStringValue::Literal(text),
                            })
                        } else {
                            Some(ResolvedValue {
                                value: StaticStringValue::MultilingualDynamicLang(branches),
                                var_bytes,
                            })
                        }
                    }
                    _ => Some(ResolvedValue {
                        value: StaticStringValue::Multilingual(branches),
                        var_bytes,
                    }),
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
                                None => unique = Some(resolved.value),
                                Some(prev) if prev == &resolved.value => {}
                                Some(_) => return None,
                            }
                        }
                        _ => return None,
                    }
                }
                let value = unique?;
                let var_bytes = value.total_bytes();
                (var_bytes <= MAX_RESOLVED_BYTES).then_some(ResolvedValue { value, var_bytes })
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
    ) -> Option<ResolvedValue> {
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
        self.assignment_depth += 1;
        let resolved = match self.body.stmt(assign_stmt_id) {
            Stmt::Assign { target, value } => {
                let target_id = ExprId::from_idx(*target);
                if matches!(self.body.expr(target_id), Expr::Path(_))
                    && self.infer.is_local_write(target_id)
                {
                    self.resolve_expr(ExprId::from_idx(*value), depth, &mut local_budget_hit)
                        .filter(|r| r.value.total_bytes() <= MAX_RESOLVED_BYTES)
                } else {
                    None
                }
            }
            _ => None,
        };
        self.assignment_depth -= 1;

        self.visiting.remove(&assign_stmt_id);
        if local_budget_hit {
            *budget_hit = true;
        } else {
            self.stmt_cache.insert(assign_stmt_id, resolved.clone());
        }
        resolved
    }

    fn concat_values(&self, left: ResolvedValue, right: ResolvedValue) -> Option<ResolvedValue> {
        let var_bytes = left.var_bytes.saturating_add(right.var_bytes);
        if var_bytes > MAX_RESOLVED_BYTES {
            return None;
        }
        let multilingual_cap =
            if var_bytes > 0 { MAX_RESOLVED_BYTES } else { MAX_MULTILINGUAL_BYTES };
        let both_exhaustive = matches!(
            (&left.value, &right.value),
            (StaticStringValue::Multilingual(_), StaticStringValue::Multilingual(_))
        );
        let value = match (left.value, right.value) {
            (StaticStringValue::Literal(mut a), StaticStringValue::Literal(b)) => {
                if self.assignment_depth > 0 && a.len().saturating_add(b.len()) > MAX_RESOLVED_BYTES
                {
                    return None;
                }
                a.push_str(&b);
                StaticStringValue::Literal(a)
            }
            // Appending or prepending a non-empty literal turns an omitted translation
            // (which produces `""` in `НСтр`) into a non-empty runtime string outside the
            // listed keys, so the result is no longer exhaustive.
            (StaticStringValue::Multilingual(mut entries), StaticStringValue::Literal(b)) => {
                append_literal(&mut entries, &b, var_bytes > 0, multilingual_cap)?;
                if b.is_empty() {
                    StaticStringValue::Multilingual(entries)
                } else {
                    StaticStringValue::PartialMultilingual(entries)
                }
            }
            (StaticStringValue::Literal(a), StaticStringValue::Multilingual(mut entries)) => {
                prepend_literal(&a, &mut entries, var_bytes > 0, multilingual_cap)?;
                if a.is_empty() {
                    StaticStringValue::Multilingual(entries)
                } else {
                    StaticStringValue::PartialMultilingual(entries)
                }
            }
            (
                StaticStringValue::PartialMultilingual(mut entries),
                StaticStringValue::Literal(b),
            ) => {
                append_literal(&mut entries, &b, var_bytes > 0, multilingual_cap)?;
                StaticStringValue::PartialMultilingual(entries)
            }
            (
                StaticStringValue::Literal(a),
                StaticStringValue::PartialMultilingual(mut entries),
            ) => {
                prepend_literal(&a, &mut entries, var_bytes > 0, multilingual_cap)?;
                StaticStringValue::PartialMultilingual(entries)
            }
            // Concatenating a non-empty literal with a dynamic-selector `НСтр` adds an
            // extra runtime outcome (the literal alone when the selector matches no key),
            // so the branch set is no longer exhaustive.
            (
                StaticStringValue::MultilingualDynamicLang(entries),
                StaticStringValue::Literal(b),
            ) if b.is_empty() => StaticStringValue::MultilingualDynamicLang(entries),
            (
                StaticStringValue::Literal(a),
                StaticStringValue::MultilingualDynamicLang(entries),
            ) if a.is_empty() => StaticStringValue::MultilingualDynamicLang(entries),
            (
                StaticStringValue::Multilingual(a) | StaticStringValue::PartialMultilingual(a),
                StaticStringValue::Multilingual(b) | StaticStringValue::PartialMultilingual(b),
            ) => {
                let a_map = unique_lang_map(&a);
                let b_map = unique_lang_map(&b);
                let mut seen = FxHashSet::default();
                let mut combined = Vec::new();
                let mut total_bytes: usize = 0;
                for (lang, a_val) in &a {
                    if !seen.insert(lang.as_str()) {
                        continue;
                    }
                    if !matches!(a_map.get(lang.as_str()), Some(Some(_))) {
                        continue;
                    }
                    let Some(Some(b_val)) = b_map.get(lang.as_str()) else {
                        continue;
                    };
                    total_bytes =
                        total_bytes.saturating_add(a_val.len().saturating_add(b_val.len()));
                    if (var_bytes > 0 || !combined.is_empty()) && total_bytes > multilingual_cap {
                        return None;
                    }
                    let mut merged = String::with_capacity(a_val.len() + b_val.len());
                    merged.push_str(a_val);
                    merged.push_str(b_val);
                    combined.push((lang.clone(), merged));
                }
                if combined.is_empty() {
                    return None;
                }
                let exact_match = both_exhaustive
                    && combined.len() == a_map.len()
                    && combined.len() == b_map.len();
                if exact_match {
                    StaticStringValue::Multilingual(combined)
                } else {
                    StaticStringValue::PartialMultilingual(combined)
                }
            }
            _ => return None,
        };
        Some(ResolvedValue { value, var_bytes })
    }
}

fn append_literal(
    entries: &mut [(String, String)],
    suffix: &str,
    from_var: bool,
    cap: usize,
) -> Option<()> {
    let cap_fanout = from_var || entries.len() > 1;
    let mut total_bytes: usize = 0;
    for (_, val) in entries {
        total_bytes = total_bytes.saturating_add(val.len().saturating_add(suffix.len()));
        if cap_fanout && total_bytes > cap {
            return None;
        }
        val.push_str(suffix);
    }
    Some(())
}

fn prepend_literal(
    prefix: &str,
    entries: &mut [(String, String)],
    from_var: bool,
    cap: usize,
) -> Option<()> {
    let cap_fanout = from_var || entries.len() > 1;
    let mut total_bytes: usize = 0;
    for (_, val) in entries {
        total_bytes = total_bytes.saturating_add(prefix.len().saturating_add(val.len()));
        if cap_fanout && total_bytes > cap {
            return None;
        }
        val.insert_str(0, prefix);
    }
    Some(())
}

fn unique_lang_map(entries: &[(String, String)]) -> FxHashMap<&str, Option<&str>> {
    let mut map = FxHashMap::default();
    for (lang, val) in entries {
        map.entry(lang.as_str())
            .and_modify(|slot: &mut Option<&str>| {
                if *slot != Some(val.as_str()) {
                    *slot = None;
                }
            })
            .or_insert(Some(val.as_str()));
    }
    map
}
