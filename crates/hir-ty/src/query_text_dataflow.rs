use std::cell::Cell;
use std::sync::Arc;
use stdx::case::fold_lower_per_char;

use bsl_types::kind::{Projection, TypeId, TypeKind};
use cfg::{CfgEdgeType, CfgVertex};
use dataflow::reaching_defs::DefSite;
use dataflow::{DataflowSolver, Direction, Lattice, Transfer};
use hir_def::body::{Body, BodySourceMap};
use hir_def::hir::{BinaryOp, Expr, ExprIdx, Literal, Stmt, StmtIdx};
use hir_def::{
    BindingId, DefWithBodyId, ExprId, IdConversion, MethodId, MethodIdInput, Name, StmtId,
};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::body_flow::BodyFlow;
use crate::db::HirDatabase;
use crate::infer::{
    argument_passing_in_binding_for_db, classify_self_write_target, type_may_be_module_self,
    BodyInferenceResult, InferOwnerResult, SelfWriteTarget,
};
use crate::method_lookup::{is_value_table_arm_id, projection_of_query_receiver_id};
use crate::possible_writes::{argument_rebinding, Rebinding};
use crate::sdbl_bridge::package_to_projections;

pub(crate) fn refine_query_at_use_site(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    use_expr_id: ExprId,
    name: &Name,
    body: &Body,
) -> Option<Arc<[Option<Arc<Projection>>]>> {
    let DefWithBodyId::Method(local_id) = owner else {
        return None;
    };

    let dispatch_stmt_id = body.enclosing_stmt(use_expr_id)?;
    let literals = literal_text_defs(db, file_id, local_id, body, dispatch_stmt_id, name)?.literals;

    let mut candidate: Option<Arc<[Option<Arc<Projection>>]>> = None;
    for literal in literals {
        let projections = projections_of_literal(db, file_id, owner, literal)?;
        match &candidate {
            None => candidate = Some(projections),
            Some(prev) if projections_eq_ignoring_provenance(prev, &projections) => (),
            Some(_) => return None,
        }
    }
    candidate
}

struct LiteralTextDefs {
    literals: Vec<ExprId>,
    /// Definitions under both `Текст` and `Text` reach the statement. Reaching definitions
    /// keep the two spellings apart, so a write under one does not kill a write under the
    /// other, and the literals then include texts already replaced.
    both_spellings: bool,
}

/// The string literals assigned to `<receiver>.Текст` / `.Text` by every definition reaching
/// `stmt`. `None` when nothing reaches it or some definition is not such an assignment.
fn literal_text_defs(
    db: &dyn HirDatabase,
    file_id: FileId,
    local_id: hir_def::MethodKey,
    body: &Body,
    stmt: StmtId,
    receiver: &Name,
) -> Option<LiteralTextDefs> {
    let receiver_lower = fold_lower_per_char(receiver.as_str());
    let composite_ru = format!("{receiver_lower}.текст");
    let composite_en = format!("{receiver_lower}.text");

    let method_defs = db.method_reaching_definitions(MethodIdInput::new(
        db,
        hir_def::MethodId { module: hir_def::ModuleId::new(file_id), local_id },
    ))?;

    let mut defs = method_defs.defs_for_var_at_stmt(&composite_ru, stmt).unwrap_or_default();
    let ru_count = defs.len();
    if let Some(en_defs) = method_defs.defs_for_var_at_stmt(&composite_en, stmt) {
        defs.extend(en_defs);
    }
    if defs.is_empty() {
        return None;
    }
    let both_spellings = ru_count > 0 && defs.len() > ru_count;

    let literals = defs
        .into_iter()
        .map(|def| {
            let DefSite::Assignment(stmt_raw) = def.def_site else {
                return None;
            };
            let Stmt::Assign { value, .. } = body.stmt(StmtId::from_raw(stmt_raw)) else {
                return None;
            };
            let value_id = ExprId::from_idx(*value);
            matches!(body.expr(value_id), Expr::Literal(Literal::String(_))).then_some(value_id)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(LiteralTextDefs { literals, both_spellings })
}

fn projections_eq_ignoring_provenance(
    a: &[Option<Arc<Projection>>],
    b: &[Option<Arc<Projection>>],
) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| match (x, y) {
            (None, None) => true,
            (Some(x), Some(y)) => {
                x.fields.len() == y.fields.len()
                    && x.raw_sdbl_types == y.raw_sdbl_types
                    && x.fields
                        .iter()
                        .zip(y.fields.iter())
                        .all(|(fx, fy)| fx.name == fy.name && fx.ty == fy.ty)
            }
            _ => false,
        })
}

fn projections_of_literal(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    literal: ExprId,
) -> Option<Arc<[Option<Arc<Projection>>]>> {
    let pkg = hir_def::sdbl_package_for(db, file_id, owner, literal)?;

    if pkg.queries().is_empty() {
        return None;
    }
    Some(package_to_projections(db, &pkg).into())
}

/// A string literal that is the whole text of a `Запрос` object at a call executing it in this method.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutedQueryText {
    pub literal: ExprId,
    /// Parameters whose every binding on a receiver of that name in this method is a value
    /// table, when the method binds that receiver's parameters in no other way.
    pub value_table_parameters: Vec<Name>,
}

/// The literals that are the whole query text at an execution of a `Запрос` held in a plain
/// name. Definitions of `<name>.Текст` follow the name, not the object, so an execution has no
/// recovered text when the object is reachable under another name (handed to a call, assigned
/// elsewhere) or the name is rebound between the text and the call.
pub fn executed_query_texts(db: &dyn HirDatabase, method: MethodId) -> Vec<ExecutedQueryText> {
    let body = db.method_body_ref(MethodIdInput::new(db, method));
    let infer = db.infer_method(MethodIdInput::new(db, method));
    let lower = db.method_lower(MethodIdInput::new(db, method));
    let source_map = lower.as_deref().map(|lower| &lower.source_map);

    let mut texts: Vec<ExecutedQueryText> = Vec::new();
    for (call_id, expr) in body.exprs_iter() {
        let Some((receiver, called, _)) = as_method_call(body, expr) else {
            continue;
        };
        if !is_any_of(called, &["Выполнить", "Execute", "ВыполнитьПакет", "ExecuteBatch"])
        {
            continue;
        }
        let Expr::Path(query) = body.expr_idx(receiver) else {
            continue;
        };
        let is_query_object = infer
            .expr_types
            .get(&ExprId::from_idx(receiver))
            .is_some_and(|&ty| projection_of_query_receiver_id(db, ty).is_some());
        if !is_query_object {
            continue;
        }
        let Some(stmt) = body.enclosing_stmt(call_id) else {
            continue;
        };
        let Some(LiteralTextDefs { literals, both_spellings }) =
            literal_text_defs(db, method.module.file_id, method.local_id, body, stmt, query)
        else {
            continue;
        };
        if both_spellings
            || is_shared(body, query)
            || is_rebound_after_text(db, method, body, query, &literals, stmt)
        {
            continue;
        }

        let value_table_parameters =
            value_table_parameters(db, body, &infer, source_map, query, call_id);
        for literal in literals {
            if texts.iter().all(|text| text.literal != literal) {
                texts.push(ExecutedQueryText {
                    literal,
                    value_table_parameters: value_table_parameters.clone(),
                });
            }
        }
    }
    texts
}

/// `receiver.method(args)`. The body spells a method call as a call of a field.
fn as_method_call<'a>(
    body: &'a Body,
    expr: &'a Expr,
) -> Option<(ExprIdx, &'a Name, &'a [ExprIdx])> {
    match expr {
        Expr::MethodCall { receiver, method, args } => Some((*receiver, method, args)),
        Expr::Call { callee, args } => match body.expr_idx(*callee) {
            Expr::Field { base, field } => Some((*base, field, args)),
            _ => None,
        },
        _ => None,
    }
}

fn is_any_of(name: &Name, candidates: &[&str]) -> bool {
    candidates.iter().any(|candidate| stdx::case::eq_ignore_case(name.as_str(), candidate))
}

fn is_path_named(body: &Body, expr: ExprIdx, name: &Name) -> bool {
    matches!(body.expr_idx(expr), Expr::Path(path) if stdx::case::eq_ignore_case(path.as_str(), name.as_str()))
}

/// The object in `query` may change under another name: some call takes `query` or its `Текст`
/// as an argument, or `query` is assigned to something else.
fn is_shared(body: &Body, query: &Name) -> bool {
    let assigned_elsewhere = body.stmts_iter().any(|(_, stmt)| {
        matches!(stmt, Stmt::Assign { value, .. } if is_path_named(body, *value, query))
    });
    assigned_elsewhere
        || body.exprs_iter().any(|(_, expr)| {
            let args = match expr {
                Expr::Call { args, .. }
                | Expr::MethodCall { args, .. }
                | Expr::New { args, .. } => args,
                _ => return false,
            };
            args.iter().any(|&arg| {
            is_path_named(body, arg, query)
                || matches!(
                    body.expr_idx(arg),
                    Expr::Field { base, field }
                        if is_path_named(body, *base, query) && is_any_of(field, &["Текст", "Text"])
                )
        })
        })
}

/// `query` names another object at `call` than at some assignment of a text literal: the
/// definitions of the name reaching the two statements differ. A definition of `<name>.Текст`
/// survives a rebinding of the name, so without this check a text written into a replaced
/// object would pass for the executed one.
fn is_rebound_after_text(
    db: &dyn HirDatabase,
    method: MethodId,
    body: &Body,
    query: &Name,
    literals: &[ExprId],
    call: StmtId,
) -> bool {
    let Some(method_defs) = db.method_reaching_definitions(MethodIdInput::new(db, method)) else {
        return true;
    };
    let query_lower = fold_lower_per_char(query.as_str());
    let defs_at = |stmt| -> Option<FxHashSet<_>> {
        Some(method_defs.defs_for_var_at_stmt(&query_lower, stmt)?.into_iter().collect())
    };
    let Some(at_call) = defs_at(call) else {
        return true;
    };
    literals.iter().any(|&literal| {
        body.enclosing_stmt(literal).and_then(defs_at).is_none_or(|at_text| at_text != at_call)
    })
}

/// Parameter names that every `query.УстановитьПараметр("<Name>", Value)` of the body binds to
/// a value table, at least one of them written before `execution`. Empty when the body binds
/// the parameters of `query` in another way: through `Параметры` or with a name that is not a
/// string literal.
fn value_table_parameters(
    db: &dyn HirDatabase,
    body: &Body,
    infer: &BodyInferenceResult,
    source_map: Option<&BodySourceMap>,
    query: &Name,
    execution: ExprId,
) -> Vec<Name> {
    let execution_start =
        source_map.and_then(|map| map.expr_range(execution)).map(|range| range.start());
    // A binding written only after the call leaves the parameter unset at it. Text order is
    // not control flow, so a binding before the call is required, not proven to reach it.
    let precedes_execution = |binding: ExprId| {
        let binding_start =
            source_map.and_then(|map| map.expr_range(binding)).map(|range| range.start());
        matches!((binding_start, execution_start), (Some(b), Some(e)) if b < e)
    };
    let mut bindings: Vec<(Name, bool, bool)> = Vec::new();
    for (binding_id, expr) in body.exprs_iter() {
        if let Expr::Field { base, field } = expr {
            if is_path_named(body, *base, query) && is_any_of(field, &["Параметры", "Parameters"])
            {
                return Vec::new();
            }
            continue;
        }
        let Some((receiver, method, args)) = as_method_call(body, expr) else {
            continue;
        };
        if !is_path_named(body, receiver, query)
            || !is_any_of(method, &["УстановитьПараметр", "SetParameter"])
        {
            continue;
        }
        let Some(&name_arg) = args.first() else {
            continue;
        };
        let Expr::Literal(Literal::String(name)) = body.expr_idx(name_arg) else {
            return Vec::new();
        };
        let Some(&value_arg) = args.get(1) else {
            continue;
        };
        let is_value_table = infer
            .expr_types
            .get(&ExprId::from_idx(value_arg))
            .is_some_and(|&ty| is_value_table_arm_id(db, ty));
        let precedes = precedes_execution(binding_id);
        match bindings
            .iter_mut()
            .find(|(bound, _, _)| stdx::case::eq_ignore_case(bound.as_str(), name))
        {
            Some((_, all_value_tables, any_precedes)) => {
                *all_value_tables &= is_value_table;
                *any_precedes |= precedes;
            }
            None => bindings.push((Name::from(name.as_str()), is_value_table, precedes)),
        }
    }
    bindings
        .into_iter()
        .filter(|(_, all_value_tables, any_precedes)| *all_value_tables && *any_precedes)
        .map(|(name, _, _)| name)
        .collect()
}

/// Byte ranges in `query_text` for a single `SDBL_LIKE_EXPR`:
/// - `diag_range`: full tight `SDBL_LIKE_EXPR` span reported by `SdblDiagnostic::LikeUsage`;
/// - `like_kw_range`: the `ПОДОБНО`/`LIKE` keyword token;
/// - `pattern_range`: tight span of the pattern operand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SdblLikeSpan {
    pub diag_range: (u32, u32),
    pub like_kw_range: (u32, u32),
    pub pattern_range: (u32, u32),
}

/// Flow-sensitive facts about a string literal holding an SDBL query in a single body
/// (method, module code, or spliced extension body).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryLiteralFlowFacts {
    /// Sorted `diag_range` spans of `SDBL_LIKE_EXPR` nodes in this literal that reach a `Запрос` /
    /// `Query` constructor or `<q>.Текст` / `<q>.Text` assignment.
    pub attested_like_ranges: Box<[(u32, u32)]>,
    /// Sorted `diag_range` spans of `SDBL_LIKE_EXPR` nodes in this literal whose `ПОДОБНО`/`LIKE`
    /// keyword or pattern operand flows through at least one `СтрЗаменить` or `СтрШаблон`
    /// substitution within this body with no unmodified copy escaping on any reachable path.
    pub rewritten_like_ranges: Box<[(u32, u32)]>,
}

impl QueryLiteralFlowFacts {
    pub fn is_like_range_attested(&self, start: u32, end: u32) -> bool {
        self.attested_like_ranges.binary_search(&(start, end)).is_ok()
    }

    pub fn is_like_range_rewritten(&self, start: u32, end: u32) -> bool {
        self.rewritten_like_ranges.binary_search(&(start, end)).is_ok()
    }
}

#[derive(Debug, Clone, Copy)]
struct TrackedLikeItem {
    lit_idx: usize,
    span: SdblLikeSpan,
}

const QUERY_FLOW_WORK_BUDGET: usize = 1_000_000;
const MAX_CONST_STR_BYTES: usize = 16_384;
const MAX_SCAN_BYTES: usize = 16 * 1024 * 1024;

/// Computes [`QueryLiteralFlowFacts`] for all `literals` of `flow` in one forward CFG fixpoint
/// pass over `flow.cfg(db)` combined with `infer`'s inferred receiver types and resolved call
/// bindings.
///
/// Tracks scalar string variables and unshared local `Query` objects (`З.Текст` / `З.Text`).
/// Writes to containers, arbitrary object fields, or shared `Query` aliases conservatively escape.
///
/// Known deliberate boundaries (`shortcut:`):
/// - shortcut: no path-sensitive boolean correlation (`guarded_vars`/`bool_equivs`), upgrade only
///   if real 1C codebases routinely route ADO SQL and SDBL through shared flag-correlated locals.
/// - shortcut: `СтрЗаменить`/`СтрШаблон` touching a LIKE span is treated as an effective rewrite
///   without re-parsing resulting SDBL or tracking dormant LIKEs re-broken by later edits, upgrade
///   only if real code replaces one computed LIKE with another computed LIKE.
/// - shortcut: no symbolic exception-freedom analysis beyond trivial literal/path assignments and
///   pure platform inspectors; statements inside `Попытка` conservatively route to `Исключение`.
///
/// Returns `None` if the CFG solver exhausted its work/iteration budget or did not converge.
pub fn query_literal_flow_facts(
    db: &dyn HirDatabase,
    flow: &BodyFlow,
    infer: &InferOwnerResult,
    is_method: bool,
    referenced_module_vars: &FxHashSet<String>,
    literals: &[(ExprId, &str, &[SdblLikeSpan])],
) -> Option<FxHashMap<ExprId, QueryLiteralFlowFacts>> {
    if literals.is_empty() {
        return Some(FxHashMap::default());
    }

    let body = flow.body();
    let cfg = flow.cfg(db);

    let mut tracked_items: Vec<TrackedLikeItem> = Vec::new();
    let mut lit_item_ranges: FxHashMap<ExprId, std::ops::Range<usize>> = FxHashMap::default();
    let mut lit_query_texts: Vec<&str> = Vec::with_capacity(literals.len());
    for (lit_idx, &(expr_id, query_text, spans)) in literals.iter().enumerate() {
        lit_query_texts.push(query_text);
        if spans.is_empty() {
            continue;
        }
        let start = tracked_items.len();
        for &span in spans {
            tracked_items.push(TrackedLikeItem { lit_idx, span });
        }
        lit_item_ranges.insert(expr_id, start..tracked_items.len());
    }
    if tracked_items.is_empty() {
        return Some(FxHashMap::default());
    }

    let torn_methods = infer.text_flow().torn_methods(db);
    let mut builtin_calls: FxHashSet<ExprId> = FxHashSet::default();
    let mut arg_rebinding: FxHashMap<ExprId, Rebinding> = FxHashMap::default();
    for binding in infer.call_arg_bindings() {
        let facts = &binding.candidate.resolution.candidates;
        if !facts.is_empty() && facts.iter().all(|fact| fact.id.is_builtin()) {
            let shadowed_by_torn = !torn_methods.is_empty()
                && match body.expr(binding.call_expr) {
                    Expr::Path(name) => {
                        torn_methods.contains(&intern::NormName::intern(name.as_str()))
                    }
                    Expr::Call { callee, .. } => matches!(
                        body.expr_idx(*callee),
                        Expr::Path(name)
                            if torn_methods.contains(&intern::NormName::intern(name.as_str()))
                    ),
                    _ => false,
                };
            if !shadowed_by_torn {
                builtin_calls.insert(binding.call_expr);
            }
        }
        for (pos, &arg) in binding.args.iter().enumerate() {
            let rebind = argument_rebinding(argument_passing_in_binding_for_db(db, binding, pos));
            arg_rebinding.insert(arg, rebind);
        }
    }

    let mut bare_assign_targets: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut field_assign_targets: FxHashSet<ExprIdx> = FxHashSet::default();
    let mut for_each_vars: FxHashSet<BindingId> = FxHashSet::default();
    let mut body_has_dynamic_eval = false;
    let mut body_has_goto = false;
    for (_, stmt) in body.stmts_iter() {
        match stmt {
            Stmt::Assign { target, .. } => match body.expr_idx(*target) {
                Expr::Path(_) => {
                    bare_assign_targets.insert(*target);
                }
                Expr::Field { .. } => {
                    field_assign_targets.insert(*target);
                }
                _ => {}
            },
            Stmt::ForEach { var, .. } => {
                for_each_vars.insert(BindingId::from_idx(*var));
            }
            Stmt::Execute { .. } => body_has_dynamic_eval = true,
            Stmt::Goto(_) => body_has_goto = true,
            _ => {}
        }
    }

    let mut read_vars: FxHashSet<String> = FxHashSet::default();
    let mut query_typed_vars: FxHashSet<String> = FxHashSet::default();
    let mut query_text_read_vars: FxHashSet<String> = FxHashSet::default();
    let mut const_str_roots: Vec<ExprIdx> = Vec::new();
    let mut assign_rhs_by_dst: FxHashMap<String, Vec<ExprIdx>> = FxHashMap::default();
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, value } = stmt {
            if let Expr::Path(name) = body.expr_idx(*target) {
                assign_rhs_by_dst
                    .entry(fold_lower_per_char(name.as_str()))
                    .or_default()
                    .push(*value);
            }
        }
    }
    for (expr_id, expr) in body.exprs_iter() {
        match expr {
            Expr::Path(name) => {
                let var = fold_lower_per_char(name.as_str());
                if !bare_assign_targets.contains(&expr_id.to_idx()) {
                    read_vars.insert(var.clone());
                }
                if infer.type_id_of_expr(expr_id).is_some_and(|ty| is_query_type_id(db, ty)) {
                    query_typed_vars.insert(var);
                }
            }
            Expr::Field { base, field }
                if is_any_of(field, &["Текст", "Text"])
                    && !field_assign_targets.contains(&expr_id.to_idx()) =>
            {
                collect_query_text_read_bases(body, *base, &mut query_text_read_vars);
            }
            Expr::BinaryOp { op: BinaryOp::Add, lhs, rhs } => {
                const_str_roots.push(*lhs);
                const_str_roots.push(*rhs);
            }
            Expr::Call { callee, args } => {
                if let Expr::Path(name) = body.expr_idx(*callee) {
                    if is_any_of(name, &["Вычислить", "Eval"]) {
                        body_has_dynamic_eval = true;
                    } else if is_any_of(
                        name,
                        &[
                            "СтрЗаменить",
                            "StrReplace",
                            "СтрШаблон",
                            "StrTemplate",
                            "ВРег",
                            "Upper",
                            "НРег",
                            "Lower",
                            "СокрЛ",
                            "TrimL",
                            "СокрП",
                            "TrimR",
                            "СокрЛП",
                            "TrimAll",
                            "Строка",
                            "String",
                        ],
                    ) {
                        const_str_roots.extend(args.iter().copied());
                    }
                }
            }
            _ => {}
        }
    }

    // Keep constant-only string facts only for variables that feed string operations so bodies
    // with hundreds of unrelated string literals stay O(1) in state size.
    let mut const_str_vars: FxHashSet<String> = FxHashSet::default();
    if !const_str_roots.is_empty() {
        let mut visited: FxHashSet<ExprIdx> = FxHashSet::default();
        collect_expr_paths(body, &const_str_roots, &mut visited, &mut const_str_vars);
        let mut worklist: Vec<String> = const_str_vars.iter().cloned().collect();
        let mut rhs_paths: FxHashSet<String> = FxHashSet::default();
        while let Some(dst) = worklist.pop() {
            if let Some(rhss) = assign_rhs_by_dst.get(&dst) {
                rhs_paths.clear();
                collect_expr_paths(body, rhss, &mut visited, &mut rhs_paths);
                for var in rhs_paths.drain() {
                    if const_str_vars.insert(var.clone()) {
                        worklist.push(var);
                    }
                }
            }
        }
    }

    let mut param_names: FxHashSet<String> = FxHashSet::default();
    let mut byref_params: FxHashSet<String> = FxHashSet::default();
    if is_method {
        for param in body.params() {
            let binding = body.binding(param);
            let name = fold_lower_per_char(binding.name.as_str());
            if !binding.is_val {
                byref_params.insert(name.clone());
            }
            param_names.insert(name);
        }
    }

    let mut compilations =
        infer.text_flow().compilations(body, infer.owner(), infer.implicit_locals());
    if compilations.is_empty() {
        compilations.push(crate::infer::TextCompilation::default());
    }
    let local_writes = &infer.text_flow().local_writes;
    let enclosing = body.build_enclosing_stmt_index();
    let lit_enclosing: Vec<Option<StmtId>> = literals
        .iter()
        .map(|&(expr_id, _, _)| {
            enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten()
        })
        .collect();

    // Statements whose bare local assignment target is never read outside the statement itself
    // (outside loops/`Goto`): evicting dead locals immediately keeps state O(1) across long
    // straight-line sequences of template holders.
    let mut dead_after_assign_stmts: FxHashSet<StmtId> = FxHashSet::default();
    if !body_has_dynamic_eval && !body_has_goto {
        let mut loop_stmts: FxHashSet<StmtId> = FxHashSet::default();
        let top_stmts: Vec<StmtIdx> = body.body_stmts().map(IdConversion::to_idx).collect();
        collect_loop_stmts(body, &top_stmts, false, &mut loop_stmts);
        let mut read_site: FxHashMap<String, Option<StmtId>> = FxHashMap::default();
        for (expr_id, expr) in body.exprs_iter() {
            if let Expr::Path(name) = expr {
                if bare_assign_targets.contains(&expr_id.to_idx()) {
                    continue;
                }
                let var = fold_lower_per_char(name.as_str());
                let enc = enclosing.get(expr_id.into_raw().into_u32() as usize).copied().flatten();
                read_site
                    .entry(var)
                    .and_modify(|slot| {
                        if *slot != enc {
                            *slot = None;
                        }
                    })
                    .or_insert(enc);
            }
        }
        for (stmt_id, stmt) in body.stmts_iter() {
            if loop_stmts.contains(&stmt_id) {
                continue;
            }
            if let Stmt::Assign { target, .. } = stmt {
                if let Expr::Path(name) = body.expr_idx(*target) {
                    let var = fold_lower_per_char(name.as_str());
                    if read_site.get(&var).is_some_and(|slot| *slot == Some(stmt_id)) {
                        dead_after_assign_stmts.insert(stmt_id);
                    }
                }
            }
        }
    }

    let mut remaining_work = QUERY_FLOW_WORK_BUDGET;
    let remaining_scan_bytes = Cell::new(MAX_SCAN_BYTES);
    let mut attested = BitSet::default();
    let mut compiled_any = BitSet::default();
    let mut all_rewritten = vec![true; tracked_items.len()];

    for compilation in &compilations {
        let label_flow =
            crate::value_origin::compiled_labels(body, infer.owner(), &compilation.excluded);
        let active_cfg = match &label_flow {
            Some(lf) => lf.cfg(db),
            None => Arc::clone(&cfg),
        };
        let active_body = label_flow.as_ref().map_or(body, BodyFlow::body);

        let mut escaping_module_vars = referenced_module_vars.clone();
        let mut local_only_vars = param_names.clone();
        for param in &param_names {
            escaping_module_vars.remove(param);
        }
        for (stmt_id, stmt) in active_body.stmts_iter() {
            if compilation.excluded.contains(&stmt_id) {
                continue;
            }
            match stmt {
                Stmt::VarDecl { bindings } if is_method => {
                    for &var in bindings.iter() {
                        let name = fold_lower_per_char(active_body.binding_idx(var).name.as_str());
                        escaping_module_vars.remove(&name);
                        local_only_vars.insert(name);
                    }
                }
                Stmt::Assign { target, .. } => {
                    if let Expr::Path(name) = active_body.expr_idx(*target) {
                        let target_id = ExprId::from_idx(*target);
                        let var = fold_lower_per_char(name.as_str());
                        let is_private_local = local_writes.contains(&target_id)
                            || compilation.declared_writes.contains(&target_id);
                        if is_private_local {
                            local_only_vars.insert(var);
                        } else if !param_names.contains(&var) {
                            escaping_module_vars.insert(var);
                        }
                    }
                }
                _ => {}
            }
        }
        let mut exit_escaping_vars = byref_params.clone();
        exit_escaping_vars.extend(escaping_module_vars.iter().cloned());

        let exc_edges = collect_exc_edges(&active_cfg);

        let ctx = QueryFlowCtx {
            db,
            infer,
            builtin_calls: &builtin_calls,
            arg_rebinding: &arg_rebinding,
            for_each_vars: &for_each_vars,
            lit_item_ranges: &lit_item_ranges,
            tracked_items: &tracked_items,
            lit_query_texts: &lit_query_texts,
            dead_after_assign_stmts: &dead_after_assign_stmts,
            escaping_module_vars: &escaping_module_vars,
            exit_escaping_vars: &exit_escaping_vars,
            byref_params: &byref_params,
            local_only_vars: &local_only_vars,
            read_vars: &read_vars,
            const_str_vars: &const_str_vars,
            query_typed_vars: &query_typed_vars,
            query_text_read_vars: &query_text_read_vars,
            exc_edges: &exc_edges,
            remaining_scan_bytes: &remaining_scan_bytes,
            body_has_dynamic_eval,
            preproc_choices: &compilation.choices,
            excluded_stmts: &compilation.excluded,
        };

        let mut spend = |units: usize| {
            if units > remaining_work {
                remaining_work = 0;
                false
            } else {
                remaining_work -= units;
                true
            }
        };

        let max_iterations = active_cfg.vertex_count().saturating_mul(16).max(4096);
        let mut solver = DataflowSolver::new(
            Arc::clone(&active_cfg),
            (**active_body).clone(),
            QueryOriginTransfer { ctx },
        );
        solver.set_direction(Direction::Forward);
        solver.set_max_iterations(max_iterations);
        if !solver.set_bottom_factory_with_work(FlowState::unreached, 1, &mut spend) {
            return None;
        }
        solver.set_initial_state(FlowState::entering(Reach::reached(OriginState::default())));

        let result = solver.solve_with_work(&mut spend)?;
        if !result.converged() {
            return None;
        }

        // Phase 2: replay each reachable CFG vertex once from its converged entry state.
        let mut obs = FlowObservations::default();
        for block_idx in active_cfg.reverse_postorder() {
            let Some(FlowState { normal: Reach::Reached(entry_state), .. }) =
                result.block_in(block_idx)
            else {
                continue;
            };
            let Some(vertex) = active_cfg.vertex(block_idx) else {
                continue;
            };
            let mut state = (**entry_state).clone();
            match vertex {
                CfgVertex::BasicBlock(block) => {
                    for &stmt_id in block.statements() {
                        if !compilation.excluded.contains(&stmt_id) {
                            ctx.step_stmt(
                                stmt_id.into_raw(),
                                &mut state,
                                active_body,
                                None,
                                Some(&mut obs),
                            );
                        }
                    }
                }
                CfgVertex::Conditional(cond) => {
                    ctx.step_root_expr(
                        cond.condition,
                        &mut state,
                        active_body,
                        false,
                        Some(&mut obs),
                    );
                }
                CfgVertex::WhileHeader(header) => {
                    ctx.step_root_expr(
                        header.condition,
                        &mut state,
                        active_body,
                        false,
                        Some(&mut obs),
                    );
                }
                CfgVertex::LoopEntry(entry) => {
                    for &root in entry.roots() {
                        ctx.step_root_expr(root, &mut state, active_body, true, Some(&mut obs));
                    }
                }
                CfgVertex::Exit => {
                    ctx.escape_vars(&state, ctx.exit_escaping_vars, Some(&mut obs));
                    for (var, val) in &state.query_texts {
                        if !ctx.query_text_read_vars.contains(var) {
                            obs.escape_origin(val);
                        }
                    }
                }
                CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_)
                | CfgVertex::Try
                | CfgVertex::PreprocCondition(_) => {}
            }
        }

        if remaining_scan_bytes.get() == 0 {
            return None;
        }
        attested.union_in_place(&obs.attested);
        for (item_idx, item) in tracked_items.iter().enumerate() {
            let excluded = lit_enclosing[item.lit_idx]
                .is_some_and(|stmt| compilation.excluded.contains(&stmt));
            if !excluded && obs.evaluated.contains(item_idx) {
                compiled_any.insert(item_idx);
                all_rewritten[item_idx] &=
                    obs.substituted.contains(item_idx) && !obs.escaped.contains(item_idx);
            }
        }
    }

    let mut facts = FxHashMap::default();
    for (&expr_id, range) in &lit_item_ranges {
        let mut attested_vec: Vec<(u32, u32)> = range
            .clone()
            .filter(|&item_idx| attested.contains(item_idx))
            .map(|item_idx| tracked_items[item_idx].span.diag_range)
            .collect();
        attested_vec.sort_unstable();
        attested_vec.dedup();
        let mut rewritten_vec: Vec<(u32, u32)> = range
            .clone()
            .filter(|&item_idx| compiled_any.contains(item_idx) && all_rewritten[item_idx])
            .map(|item_idx| tracked_items[item_idx].span.diag_range)
            .collect();
        rewritten_vec.sort_unstable();
        rewritten_vec.dedup();
        facts.insert(
            expr_id,
            QueryLiteralFlowFacts {
                attested_like_ranges: attested_vec.into_boxed_slice(),
                rewritten_like_ranges: rewritten_vec.into_boxed_slice(),
            },
        );
    }
    Some(facts)
}

/// Sparse sorted bitset of tracked LIKE item indices so singletons stay O(1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BitSet(Vec<(u32, u64)>);

impl BitSet {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn word_len(&self) -> usize {
        self.0.len()
    }

    fn insert(&mut self, idx: usize) {
        let word = (idx / 64) as u32;
        let bit = 1u64 << (idx % 64);
        match self.0.binary_search_by_key(&word, |&(w, _)| w) {
            Ok(pos) => self.0[pos].1 |= bit,
            Err(pos) => self.0.insert(pos, (word, bit)),
        }
    }

    fn contains(&self, idx: usize) -> bool {
        let word = (idx / 64) as u32;
        let bit = 1u64 << (idx % 64);
        self.0.binary_search_by_key(&word, |&(w, _)| w).is_ok_and(|pos| (self.0[pos].1 & bit) != 0)
    }

    fn union_in_place(&mut self, other: &Self) {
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

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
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
struct LitOrigin {
    lits: BitSet,
    templated: BitSet,
    const_str: Option<Arc<str>>,
    must_string: bool,
}

impl LitOrigin {
    fn const_only(text: &str) -> Self {
        let const_str = (text.len() <= MAX_CONST_STR_BYTES).then(|| Arc::from(text));
        Self { lits: BitSet::default(), templated: BitSet::default(), const_str, must_string: true }
    }

    fn has_origin_facts(&self) -> bool {
        !self.lits.is_empty()
    }

    fn has_facts(&self) -> bool {
        self.has_origin_facts() || self.const_str.is_some()
    }

    fn work_weight(&self) -> usize {
        1usize
            .saturating_add(self.lits.word_len())
            .saturating_add(self.templated.word_len())
            .saturating_add(usize::from(self.const_str.is_some()))
    }

    fn union_in_place(&mut self, other: &Self) {
        self.lits.union_in_place(&other.lits);
        self.templated.union_in_place(&other.templated);
        if self.const_str != other.const_str {
            self.const_str = None;
        }
        self.must_string &= other.must_string;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalUse {
    ReadValue,
    AliasQuery,
    Discard,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct AbsVal {
    text: LitOrigin,
    query_text: LitOrigin,
    is_query: bool,
    is_fresh_query: bool,
}

impl AbsVal {
    fn from_text(text: LitOrigin) -> Self {
        Self { text, query_text: LitOrigin::default(), is_query: false, is_fresh_query: false }
    }

    fn from_fresh_query(query_text: LitOrigin) -> Self {
        Self { text: LitOrigin::default(), query_text, is_query: true, is_fresh_query: true }
    }

    fn union_in_place(&mut self, other: &Self) {
        self.text.union_in_place(&other.text);
        self.query_text.union_in_place(&other.query_text);
        self.is_query &= other.is_query;
        self.is_fresh_query &= other.is_fresh_query;
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct OriginState {
    vars: FxHashMap<String, LitOrigin>,
    query_texts: FxHashMap<String, LitOrigin>,
    must_queries: FxHashSet<String>,
    unshared_queries: FxHashSet<String>,
    possibly_rebound: FxHashSet<String>,
    assigned_non_query: FxHashSet<String>,
    module_vars_rebound: bool,
}

impl OriginState {
    fn set_var(&mut self, var: String, val: LitOrigin) {
        if !val.has_facts() {
            self.vars.remove(&var);
        } else {
            self.vars.insert(var, val);
        }
    }

    fn set_query_text(&mut self, var: String, val: LitOrigin) {
        if !val.has_facts() {
            self.query_texts.remove(&var);
        } else {
            self.query_texts.insert(var, val);
        }
    }

    fn kill_var(&mut self, var: &str) {
        self.vars.remove(var);
        self.query_texts.remove(var);
        self.must_queries.remove(var);
        self.unshared_queries.remove(var);
        self.possibly_rebound.remove(var);
        self.assigned_non_query.remove(var);
    }

    fn read_var(&self, var: &str) -> AbsVal {
        AbsVal {
            text: self.vars.get(var).cloned().unwrap_or_default(),
            query_text: self.query_texts.get(var).cloned().unwrap_or_default(),
            is_query: self.must_queries.contains(var),
            is_fresh_query: false,
        }
    }

    fn join_in_place(&mut self, other: &Self) {
        join_origin_map(&mut self.vars, &other.vars);
        join_origin_map(&mut self.query_texts, &other.query_texts);
        self.must_queries.retain(|v| other.must_queries.contains(v));
        self.unshared_queries.retain(|v| other.unshared_queries.contains(v));
        self.possibly_rebound.extend(other.possibly_rebound.iter().cloned());
        self.assigned_non_query.extend(other.assigned_non_query.iter().cloned());
        self.module_vars_rebound |= other.module_vars_rebound;
    }

    fn work_weight(&self) -> usize {
        let vars_w = self.vars.values().fold(0usize, |acc, v| acc.saturating_add(v.work_weight()));
        let qt_w =
            self.query_texts.values().fold(0usize, |acc, v| acc.saturating_add(v.work_weight()));
        vars_w
            .saturating_add(qt_w)
            .saturating_add(self.must_queries.len())
            .saturating_add(self.unshared_queries.len())
            .saturating_add(self.possibly_rebound.len())
            .saturating_add(self.assigned_non_query.len())
            .max(1)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum Reach {
    #[default]
    Unreached,
    Reached(Box<OriginState>),
}

impl Reach {
    fn reached(state: OriginState) -> Self {
        Self::Reached(Box::new(state))
    }

    fn join_in_place(&mut self, other: &Self) {
        match (self, other) {
            (_, Self::Unreached) => {}
            (slot @ Self::Unreached, Self::Reached(o)) => *slot = Self::Reached(o.clone()),
            (Self::Reached(s), Self::Reached(o)) => s.join_in_place(o),
        }
    }

    fn work_weight(&self) -> usize {
        match self {
            Self::Unreached => 1,
            Self::Reached(state) => state.work_weight(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct FlowState {
    normal: Reach,
    exceptional: Reach,
    skipped: Reach,
    const_branch: Option<bool>,
}

impl FlowState {
    fn unreached() -> Self {
        Self::default()
    }

    fn entering(state: Reach) -> Self {
        Self {
            normal: state,
            exceptional: Reach::Unreached,
            skipped: Reach::Unreached,
            const_branch: None,
        }
    }
}

impl Lattice for FlowState {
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

#[derive(Default)]
struct FlowObservations {
    evaluated: BitSet,
    attested: BitSet,
    substituted: BitSet,
    escaped: BitSet,
}

impl FlowObservations {
    fn mark_evaluated(&mut self, range: std::ops::Range<usize>) {
        for idx in range {
            self.evaluated.insert(idx);
        }
    }

    fn mark_attested(&mut self, set: &BitSet) {
        self.attested.union_in_place(set);
    }

    fn mark_substituted_one(&mut self, idx: usize) {
        self.substituted.insert(idx);
    }

    fn escape(&mut self, set: &BitSet) {
        self.escaped.union_in_place(set);
    }

    fn escape_origin(&mut self, origin: &LitOrigin) {
        self.escaped.union_in_place(&origin.lits);
    }

    fn escape_val(&mut self, val: &AbsVal) {
        self.escape_origin(&val.text);
        self.escape_origin(&val.query_text);
    }
}

#[derive(Clone, Copy)]
struct QueryFlowCtx<'a> {
    db: &'a dyn HirDatabase,
    infer: &'a InferOwnerResult,
    builtin_calls: &'a FxHashSet<ExprId>,
    arg_rebinding: &'a FxHashMap<ExprId, Rebinding>,
    for_each_vars: &'a FxHashSet<BindingId>,
    lit_item_ranges: &'a FxHashMap<ExprId, std::ops::Range<usize>>,
    tracked_items: &'a [TrackedLikeItem],
    lit_query_texts: &'a [&'a str],
    dead_after_assign_stmts: &'a FxHashSet<StmtId>,
    escaping_module_vars: &'a FxHashSet<String>,
    exit_escaping_vars: &'a FxHashSet<String>,
    byref_params: &'a FxHashSet<String>,
    local_only_vars: &'a FxHashSet<String>,
    read_vars: &'a FxHashSet<String>,
    const_str_vars: &'a FxHashSet<String>,
    query_typed_vars: &'a FxHashSet<String>,
    query_text_read_vars: &'a FxHashSet<String>,
    exc_edges: &'a ExcEdges,
    remaining_scan_bytes: &'a Cell<usize>,
    body_has_dynamic_eval: bool,
    preproc_choices: &'a FxHashMap<hir_def::LocalRange, bool>,
    excluded_stmts: &'a FxHashSet<StmtId>,
}

struct QueryOriginTransfer<'a> {
    ctx: QueryFlowCtx<'a>,
}

impl Transfer<FlowState> for QueryOriginTransfer<'_> {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &FlowState, body: &Body) -> FlowState {
        let mut next = state.clone();
        self.transfer_stmt_in_place(stmt_id, &mut next, body);
        next
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut FlowState, body: &Body) {
        let Reach::Reached(normal) = &mut state.normal else {
            *state = FlowState::unreached();
            return;
        };
        let stmt_id_typed = StmtId::from_raw(stmt_id);
        state.skipped = Reach::Unreached;
        state.const_branch = None;
        if self.ctx.excluded_stmts.contains(&stmt_id_typed) {
            return;
        }
        let track_exc = self.ctx.exc_edges.stmts.contains(&stmt_id_typed)
            && !is_trivial_non_raising_stmt(body, stmt_id_typed.to_idx());
        if track_exc {
            state.exceptional.join_in_place(&Reach::Reached(normal.clone()));
            self.ctx.step_stmt(stmt_id, normal, body, Some(&mut state.exceptional), None);
        } else {
            self.ctx.step_stmt(stmt_id, normal, body, None, None);
        }
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &FlowState, body: &Body) -> FlowState {
        let Reach::Reached(input) = &state.normal else {
            return FlowState::unreached();
        };
        let const_branch = const_bool_expr(body, expr_id.to_idx());
        let mut exceptional = state.exceptional.clone();
        let track_exc = self.ctx.exc_edges.exprs.contains(&expr_id)
            && !matches!(body.expr(expr_id), Expr::Literal(_));
        if track_exc {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        let mut normal = (**input).clone();
        self.ctx.step_root_expr(expr_id, &mut normal, body, false, None);
        if track_exc {
            exceptional.join_in_place(&Reach::reached(normal.clone()));
        }
        FlowState {
            normal: Reach::reached(normal),
            exceptional,
            skipped: Reach::Unreached,
            const_branch,
        }
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &FlowState) -> FlowState {
        match edge_kind {
            CfgEdgeType::Unexecutable => FlowState::unreached(),
            CfgEdgeType::Exception => FlowState::entering(state.exceptional.clone()),
            CfgEdgeType::TrueBranch if state.const_branch == Some(false) => FlowState::unreached(),
            CfgEdgeType::FalseBranch if state.const_branch == Some(true) => FlowState::unreached(),
            CfgEdgeType::FalseBranch if state.skipped != Reach::Unreached => {
                FlowState::entering(state.skipped.clone())
            }
            _ => FlowState::entering(state.normal.clone()),
        }
    }

    fn transfer_preproc_edge(
        &self,
        condition: hir_def::LocalRange,
        taken: bool,
        state: &mut FlowState,
    ) {
        if self.ctx.preproc_choices.get(&condition).is_some_and(|&active| active != taken) {
            *state = FlowState::unreached();
        }
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut FlowState, body: &Body) {
        let Reach::Reached(input) = &state.normal else {
            *state = FlowState::unreached();
            return;
        };
        let skipped = if self.ctx.for_each_vars.contains(&loop_var) {
            Reach::Reached(input.clone())
        } else {
            Reach::Unreached
        };
        let mut normal = (**input).clone();
        let name = fold_lower_per_char(body.binding(loop_var).name.as_str());
        normal.kill_var(&name);
        if self.ctx.for_each_vars.contains(&loop_var) && self.ctx.query_typed_vars.contains(&name) {
            normal.possibly_rebound.insert(name.clone());
        }
        if self.ctx.query_typed_vars.contains(&name) {
            normal.assigned_non_query.insert(name);
        }
        let mut exceptional = state.exceptional.clone();
        if self.ctx.exc_edges.loop_vars.contains(&loop_var) {
            exceptional.join_in_place(&Reach::Reached(input.clone()));
        }
        *state =
            FlowState { normal: Reach::reached(normal), exceptional, skipped, const_branch: None };
    }

    fn follows_possible_failures(&self) -> bool {
        true
    }
}

impl QueryFlowCtx<'_> {
    fn charge_scan(&self, bytes: usize) -> bool {
        let left = self.remaining_scan_bytes.get();
        if bytes >= left {
            self.remaining_scan_bytes.set(0);
            false
        } else {
            self.remaining_scan_bytes.set(left - bytes);
            true
        }
    }

    fn is_unshared_query(&self, var: &str, state: &OriginState) -> bool {
        !self.escaping_module_vars.contains(var) && state.unshared_queries.contains(var)
    }

    fn is_tracked_local(&self, var: &str) -> bool {
        self.body_has_dynamic_eval
            || self.read_vars.contains(var)
            || self.exit_escaping_vars.contains(var)
    }

    fn store_var(&self, state: &mut OriginState, var: String, val: LitOrigin) {
        if !val.has_origin_facts() && !self.const_str_vars.contains(&var) {
            state.vars.remove(&var);
        } else {
            state.set_var(var, val);
        }
    }

    fn is_resolved_builtin_call(&self, expr: ExprIdx, body: &Body) -> bool {
        let call_id = ExprId::from_idx(expr);
        self.builtin_calls.contains(&call_id)
            || matches!(
                body.expr_idx(expr),
                Expr::Call { callee, .. } if self.builtin_calls.contains(&ExprId::from_idx(*callee))
            )
    }

    fn is_query_receiver(&self, expr: ExprIdx, state: &OriginState, body: &Body) -> bool {
        if let Expr::Path(name) = body.expr_idx(expr) {
            let var = fold_lower_per_char(name.as_str());
            if state.must_queries.contains(&var) {
                return true;
            }
            if state.assigned_non_query.contains(&var)
                || state.possibly_rebound.contains(&var)
                || (state.module_vars_rebound && !self.local_only_vars.contains(&var))
            {
                return false;
            }
        }
        if matches!(body.expr_idx(expr), Expr::New { .. })
            && query_constructor_args(self.db, self.infer, body, expr).is_some()
        {
            return true;
        }
        self.infer
            .type_id_of_expr(ExprId::from_idx(expr))
            .is_some_and(|ty| is_query_type_id(self.db, ty))
    }

    fn escape_vars(
        &self,
        state: &OriginState,
        vars: &FxHashSet<String>,
        obs: Option<&mut FlowObservations>,
    ) {
        let Some(obs) = obs else {
            return;
        };
        for (var, val) in &state.vars {
            if vars.contains(var) {
                obs.escape_origin(val);
            }
        }
        for (var, val) in &state.query_texts {
            if vars.contains(var) {
                obs.escape_origin(val);
            }
        }
    }

    fn invalidate_module_vars_on_call(
        &self,
        state: &mut OriginState,
        obs: Option<&mut FlowObservations>,
    ) {
        self.escape_vars(state, self.exit_escaping_vars, obs);
        state
            .vars
            .retain(|v, _| self.local_only_vars.contains(v) && !self.byref_params.contains(v));
        state
            .query_texts
            .retain(|v, _| self.local_only_vars.contains(v) && !self.byref_params.contains(v));
        state
            .must_queries
            .retain(|v| self.local_only_vars.contains(v) && !self.byref_params.contains(v));
        state.unshared_queries.retain(|v| !self.byref_params.contains(v));
        for var in self.byref_params {
            if self.query_typed_vars.contains(var) {
                state.possibly_rebound.insert(var.clone());
            }
        }
        state.module_vars_rebound = true;
    }

    fn escape_all_scope_vars(&self, state: &mut OriginState, obs: Option<&mut FlowObservations>) {
        if let Some(obs) = obs {
            for val in state.vars.values() {
                obs.escape_origin(val);
            }
            for val in state.query_texts.values() {
                obs.escape_origin(val);
            }
        }
        state.vars.clear();
        state.query_texts.clear();
        for var in state.must_queries.drain() {
            state.possibly_rebound.insert(var);
        }
        for var in self.query_typed_vars {
            state.possibly_rebound.insert(var.clone());
        }
        state.unshared_queries.clear();
        state.module_vars_rebound = true;
    }

    fn share_query_var(
        &self,
        var: &str,
        state: &mut OriginState,
        obs: Option<&mut FlowObservations>,
    ) {
        if let Some(existing) = state.query_texts.remove(var) {
            if let Some(obs) = obs {
                obs.escape_origin(&existing);
            }
        }
        state.unshared_queries.remove(var);
    }

    fn invalidate_self_write(
        &self,
        target: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        obs: Option<&mut FlowObservations>,
    ) {
        let Some((self_base, write_target)) = classify_self_write_target(body, target) else {
            return;
        };
        let may_be_self = match body.expr_idx(self_base) {
            Expr::New { .. } | Expr::Literal(_) => false,
            _ => self
                .infer
                .type_id_of_expr(ExprId::from_idx(self_base))
                .is_none_or(|ty| type_may_be_module_self(self.db, ty)),
        };
        if !may_be_self {
            return;
        }
        match write_target {
            SelfWriteTarget::Name(norm) => {
                let var = norm.as_str();
                if !self.local_only_vars.contains(var) {
                    state.vars.remove(var);
                    state.query_texts.remove(var);
                    if state.must_queries.remove(var) || self.query_typed_vars.contains(var) {
                        state.possibly_rebound.insert(var.to_owned());
                    }
                }
            }
            SelfWriteTarget::AnyDynamic => {
                self.escape_vars(state, self.escaping_module_vars, obs);
                state.vars.retain(|v, _| self.local_only_vars.contains(v));
                state.query_texts.retain(|v, _| self.local_only_vars.contains(v));
                state.must_queries.retain(|v| self.local_only_vars.contains(v));
                state.module_vars_rebound = true;
            }
        }
    }

    fn escape_expr(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        mut obs: Option<&mut FlowObservations>,
    ) {
        let val = self.eval_expr(expr, state, body, EvalUse::AliasQuery, obs.as_deref_mut());
        if let Some(obs) = obs {
            obs.escape_val(&val);
        }
    }

    fn step_root_expr(
        &self,
        expr_id: ExprId,
        state: &mut OriginState,
        body: &Body,
        escape_result: bool,
        mut obs: Option<&mut FlowObservations>,
    ) {
        let expr = ExprIdx::from_raw(expr_id.into_raw());
        let use_kind = if escape_result { EvalUse::AliasQuery } else { EvalUse::Discard };
        let val = self.eval_expr(expr, state, body, use_kind, obs.as_deref_mut());
        if escape_result {
            if let Some(obs) = obs {
                obs.escape_val(&val);
            }
        }
    }

    fn step_stmt(
        &self,
        stmt_raw: RawIdx,
        state: &mut OriginState,
        body: &Body,
        mut exceptional: Option<&mut Reach>,
        mut obs: Option<&mut FlowObservations>,
    ) {
        let stmt_idx = StmtIdx::from_raw(stmt_raw);
        match body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, value } => {
                let rhs =
                    self.eval_expr(*value, state, body, EvalUse::AliasQuery, obs.as_deref_mut());
                if let Some(exc) = exceptional.as_deref_mut() {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
                match body.expr_idx(*target) {
                    Expr::Path(name) => {
                        let dst_var = fold_lower_per_char(name.as_str());
                        let src_path = match body.expr_idx(*value) {
                            Expr::Path(src) => Some(fold_lower_per_char(src.as_str())),
                            _ => None,
                        };
                        if src_path.as_deref() == Some(dst_var.as_str()) {
                            return;
                        }
                        let dead_after = !self.exit_escaping_vars.contains(&dst_var)
                            && self.dead_after_assign_stmts.contains(&StmtId::from_raw(stmt_raw));
                        let keep_dst = !dead_after && self.is_tracked_local(&dst_var);
                        let rhs_is_query =
                            rhs.is_query || self.is_query_receiver(*value, state, body);

                        if let Some(src_var) = src_path {
                            let src_has_query = rhs_is_query
                                || state.query_texts.contains_key(&src_var)
                                || state.unshared_queries.contains(&src_var);
                            state.kill_var(&dst_var);
                            if src_has_query {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                                if let Some(obs) = obs {
                                    obs.escape_origin(&rhs.query_text);
                                }
                            }
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                if rhs_is_query {
                                    state.must_queries.insert(dst_var);
                                } else if self.query_typed_vars.contains(&dst_var) {
                                    state.assigned_non_query.insert(dst_var);
                                }
                            } else if !rhs_is_query && self.query_typed_vars.contains(&dst_var) {
                                state.assigned_non_query.insert(dst_var);
                            }
                            return;
                        }

                        state.kill_var(&dst_var);
                        if rhs.is_fresh_query && !self.escaping_module_vars.contains(&dst_var) {
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                state.must_queries.insert(dst_var.clone());
                                state.unshared_queries.insert(dst_var.clone());
                                state.set_query_text(dst_var, rhs.query_text);
                            } else if let Some(obs) = obs {
                                obs.escape_origin(&rhs.query_text);
                            }
                        } else {
                            if keep_dst {
                                self.store_var(state, dst_var.clone(), rhs.text);
                                if rhs_is_query {
                                    state.must_queries.insert(dst_var);
                                } else if self.query_typed_vars.contains(&dst_var) {
                                    state.assigned_non_query.insert(dst_var);
                                }
                            } else if !rhs_is_query && self.query_typed_vars.contains(&dst_var) {
                                state.assigned_non_query.insert(dst_var);
                            }
                            if !rhs.query_text.lits.is_empty() {
                                if let Some(obs) = obs {
                                    obs.escape_origin(&rhs.query_text);
                                }
                            }
                        }
                    }
                    Expr::Field { base, field } => {
                        let is_query = is_any_of(field, &["Текст", "Text"])
                            && self.is_query_receiver(*base, state, body);
                        if is_query {
                            if let Some(obs) = obs.as_deref_mut() {
                                obs.mark_attested(&rhs.text.lits);
                            }
                            if let Expr::Path(q_name) = body.expr_idx(*base) {
                                let q_var = fold_lower_per_char(q_name.as_str());
                                if self.is_unshared_query(&q_var, state) {
                                    state.set_query_text(q_var, rhs.text);
                                    if !rhs.query_text.lits.is_empty() {
                                        if let Some(obs) = obs {
                                            obs.escape_origin(&rhs.query_text);
                                        }
                                    }
                                    return;
                                }
                            }
                        }
                        self.escape_untracked_target(*base, state, body, obs.as_deref_mut());
                        self.invalidate_self_write(*target, state, body, obs.as_deref_mut());
                        if let Expr::Path(src) = body.expr_idx(*value) {
                            let src_var = fold_lower_per_char(src.as_str());
                            if rhs.is_query
                                || self.is_query_receiver(*value, state, body)
                                || state.query_texts.contains_key(&src_var)
                            {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                            }
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&rhs);
                        }
                    }
                    _ => {
                        self.escape_untracked_target(*target, state, body, obs.as_deref_mut());
                        self.invalidate_self_write(*target, state, body, obs.as_deref_mut());
                        if let Expr::Path(src) = body.expr_idx(*value) {
                            let src_var = fold_lower_per_char(src.as_str());
                            if rhs.is_query
                                || self.is_query_receiver(*value, state, body)
                                || state.query_texts.contains_key(&src_var)
                            {
                                self.share_query_var(&src_var, state, obs.as_deref_mut());
                            }
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&rhs);
                        }
                    }
                }
            }
            Stmt::Expr(expr) => {
                let _ = self.eval_expr(*expr, state, body, EvalUse::Discard, obs);
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    self.escape_expr(*expr, state, body, obs);
                }
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::Execute { expr } => {
                self.escape_expr(*expr, state, body, obs.as_deref_mut());
                self.escape_all_scope_vars(state, obs);
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                self.escape_expr(*event, state, body, obs.as_deref_mut());
                self.escape_expr(*handler, state, body, obs);
                if let Some(exc) = exceptional {
                    exc.join_in_place(&Reach::reached(state.clone()));
                }
            }
            Stmt::VarDecl { .. }
            | Stmt::If(_)
            | Stmt::PreprocIf(_)
            | Stmt::While { .. }
            | Stmt::For { .. }
            | Stmt::ForEach { .. }
            | Stmt::Try { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
        }
    }

    fn escape_untracked_target(
        &self,
        target: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        mut obs: Option<&mut FlowObservations>,
    ) {
        match body.expr_idx(target) {
            Expr::Index { base, index } => {
                self.escape_untracked_target(*base, state, body, obs.as_deref_mut());
                self.escape_expr(*index, state, body, obs);
            }
            Expr::Field { base, .. } => {
                self.escape_untracked_target(*base, state, body, obs);
            }
            Expr::Path(_) => {}
            _ => self.escape_expr(target, state, body, obs),
        }
    }

    fn eval_expr(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let expr_id = ExprId::from_idx(expr);
        if body.is_torn_expression(expr_id) {
            self.escape_all_scope_vars(state, obs.as_deref_mut());
            if let Some(range) = self.lit_item_ranges.get(&expr_id) {
                if let Some(obs) = obs {
                    obs.mark_evaluated(range.clone());
                    let mut set = BitSet::default();
                    for idx in range.clone() {
                        set.insert(idx);
                    }
                    obs.escape(&set);
                }
            }
            return AbsVal::default();
        }
        if let Some(range) = self.lit_item_ranges.get(&expr_id) {
            if let Some(obs) = obs {
                obs.mark_evaluated(range.clone());
            }
            let mut lits = BitSet::default();
            for item_idx in range.clone() {
                lits.insert(item_idx);
            }
            let lit_idx = self.tracked_items[range.start].lit_idx;
            let raw_text = match body.expr_idx(expr) {
                Expr::Literal(Literal::String(raw)) => raw.as_str(),
                _ => self.lit_query_texts[lit_idx],
            };
            let const_str = (raw_text.len() <= MAX_CONST_STR_BYTES).then(|| Arc::from(raw_text));
            return AbsVal::from_text(LitOrigin {
                lits,
                templated: BitSet::default(),
                const_str,
                must_string: true,
            });
        }

        match body.expr_idx(expr) {
            Expr::Literal(Literal::String(s)) => AbsVal::from_text(LitOrigin::const_only(s)),
            Expr::Path(name) => state.read_var(&fold_lower_per_char(name.as_str())),
            Expr::Field { base, field } => {
                if let Expr::Path(p) = body.expr_idx(*base) {
                    if is_any_of(p, &["Символы", "Chars"]) {
                        if is_any_of(field, &["ПС", "LF"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\n"));
                        }
                        if is_any_of(field, &["ВК", "CR"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\r"));
                        }
                        if is_any_of(field, &["Таб", "Tab"]) {
                            return AbsVal::from_text(LitOrigin::const_only("\t"));
                        }
                    }
                }
                if is_any_of(field, &["Текст", "Text"]) {
                    if let Expr::Path(q_name) = body.expr_idx(*base) {
                        if self.is_query_receiver(*base, state, body) {
                            let q_var = fold_lower_per_char(q_name.as_str());
                            if self.is_unshared_query(&q_var, state) {
                                return AbsVal::from_text(
                                    state.query_texts.get(&q_var).cloned().unwrap_or_default(),
                                );
                            }
                            let base_val = self.eval_expr(
                                *base,
                                state,
                                body,
                                EvalUse::ReadValue,
                                obs.as_deref_mut(),
                            );
                            return AbsVal::from_text(base_val.query_text);
                        }
                    } else {
                        let base_val = self.eval_expr(
                            *base,
                            state,
                            body,
                            EvalUse::ReadValue,
                            obs.as_deref_mut(),
                        );
                        if self.is_query_receiver(*base, state, body) || base_val.is_query {
                            return AbsVal::from_text(base_val.query_text);
                        }
                        if let Some(obs) = obs {
                            obs.escape_val(&base_val);
                        }
                        return AbsVal::default();
                    }
                }
                if self.is_query_receiver(*base, state, body)
                    && is_any_of(
                        field,
                        &[
                            "Параметры",
                            "Parameters",
                            "МенеджерВременныхТаблиц",
                            "TempTablesManager",
                        ],
                    )
                {
                    if !matches!(body.expr_idx(*base), Expr::Path(_)) {
                        let _ = self.eval_expr(*base, state, body, EvalUse::ReadValue, obs);
                    }
                    return AbsVal::default();
                }
                if use_kind != EvalUse::Discard {
                    if let Some((self_base, SelfWriteTarget::Name(norm))) =
                        classify_self_write_target(body, expr)
                    {
                        if matches!(
                            body.expr_idx(self_base),
                            Expr::Path(p) if is_any_of(p, &["ЭтотОбъект", "ThisObject"])
                        ) && !self.local_only_vars.contains(norm.as_str())
                            && self.escaping_module_vars.contains(norm.as_str())
                        {
                            return state.read_var(norm.as_str());
                        }
                    }
                }
                self.escape_expr(*base, state, body, obs);
                AbsVal::default()
            }
            Expr::Index { base, index } => {
                if use_kind != EvalUse::Discard {
                    if let Some((self_base, SelfWriteTarget::Name(norm))) =
                        classify_self_write_target(body, expr)
                    {
                        if matches!(
                            body.expr_idx(self_base),
                            Expr::Path(p) if is_any_of(p, &["ЭтотОбъект", "ThisObject"])
                        ) && !self.local_only_vars.contains(norm.as_str())
                            && self.escaping_module_vars.contains(norm.as_str())
                        {
                            let _ = self.eval_expr(
                                *index,
                                state,
                                body,
                                EvalUse::ReadValue,
                                obs.as_deref_mut(),
                            );
                            return state.read_var(norm.as_str());
                        }
                    }
                }
                self.escape_expr(*base, state, body, obs.as_deref_mut());
                self.escape_expr(*index, state, body, obs);
                AbsVal::default()
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                let _ =
                    self.eval_expr(*condition, state, body, EvalUse::Discard, obs.as_deref_mut());
                let eval_arm =
                    |arm: ExprIdx, st: &mut OriginState, mut obs: Option<&mut FlowObservations>| {
                        let out = self.eval_expr(arm, st, body, use_kind, obs.as_deref_mut());
                        if use_kind == EvalUse::AliasQuery {
                            if let Expr::Path(p) = body.expr_idx(arm) {
                                let v = fold_lower_per_char(p.as_str());
                                if self.is_query_receiver(arm, st, body)
                                    || st.query_texts.contains_key(&v)
                                {
                                    self.share_query_var(&v, st, obs);
                                }
                            }
                        }
                        out
                    };
                match body.expr_idx(*condition) {
                    Expr::Literal(Literal::Bool(true)) => eval_arm(*then_expr, state, obs),
                    Expr::Literal(Literal::Bool(false)) => eval_arm(*else_expr, state, obs),
                    _ => {
                        let mut else_st = state.clone();
                        let mut out = eval_arm(*then_expr, state, obs.as_deref_mut());
                        let other = eval_arm(*else_expr, &mut else_st, obs);
                        state.join_in_place(&else_st);
                        out.union_in_place(&other);
                        out
                    }
                }
            }
            Expr::BinaryOp { op: BinaryOp::Add, .. } => {
                // Flatten left-associated `+` chains iteratively to avoid deep recursion.
                let mut terms: Vec<ExprIdx> = Vec::new();
                let mut cur = expr;
                while let Expr::BinaryOp { lhs, rhs, op: BinaryOp::Add } = body.expr_idx(cur) {
                    if self.lit_item_ranges.contains_key(&ExprId::from_idx(cur)) {
                        break;
                    }
                    terms.push(*rhs);
                    cur = *lhs;
                }
                terms.push(cur);
                terms.reverse();

                let mut acc =
                    self.eval_expr(terms[0], state, body, EvalUse::ReadValue, obs.as_deref_mut());
                for &rhs_expr in &terms[1..] {
                    let r = self.eval_expr(
                        rhs_expr,
                        state,
                        body,
                        EvalUse::ReadValue,
                        obs.as_deref_mut(),
                    );
                    let const_str = match (&acc.text.const_str, &r.text.const_str) {
                        (Some(a), Some(b)) if a.len() + b.len() <= MAX_CONST_STR_BYTES => {
                            let mut s = String::with_capacity(a.len() + b.len());
                            s.push_str(a);
                            s.push_str(b);
                            Some(Arc::from(s))
                        }
                        _ => None,
                    };
                    let mut lits = acc.text.lits;
                    lits.union_in_place(&r.text.lits);
                    let mut templated = acc.text.templated;
                    templated.union_in_place(&r.text.templated);
                    let must_string = acc.text.must_string && r.text.must_string;
                    acc = AbsVal::from_text(LitOrigin { lits, templated, const_str, must_string });
                }
                acc
            }
            Expr::BinaryOp { op: op @ (BinaryOp::And | BinaryOp::Or), lhs, rhs } => {
                let _ = self.eval_expr(*lhs, state, body, EvalUse::Discard, obs.as_deref_mut());
                let short_circuit = matches!(
                    (op, body.expr_idx(*lhs)),
                    (BinaryOp::And, Expr::Literal(Literal::Bool(false)))
                        | (BinaryOp::Or, Expr::Literal(Literal::Bool(true)))
                );
                if !short_circuit {
                    let _ = self.eval_expr(*rhs, state, body, EvalUse::Discard, obs);
                }
                AbsVal::default()
            }
            Expr::BinaryOp { lhs, rhs, .. } => {
                let _ = self.eval_expr(*lhs, state, body, EvalUse::Discard, obs.as_deref_mut());
                let _ = self.eval_expr(*rhs, state, body, EvalUse::Discard, obs);
                AbsVal::default()
            }
            Expr::UnaryOp { expr: inner, .. } | Expr::Await { expr: inner } => {
                let _ = self.eval_expr(*inner, state, body, EvalUse::Discard, obs);
                AbsVal::default()
            }
            Expr::Array(items) => {
                for &item in items.iter() {
                    self.escape_expr(item, state, body, obs.as_deref_mut());
                    self.share_query_if_path(item, state, body, obs.as_deref_mut());
                }
                AbsVal::default()
            }
            Expr::New { .. } => {
                if let Some((text_arg, other_args)) =
                    query_constructor_args(self.db, self.infer, body, expr)
                {
                    let src = text_arg
                        .map(|arg| {
                            self.eval_expr(arg, state, body, EvalUse::ReadValue, obs.as_deref_mut())
                        })
                        .unwrap_or_default();
                    for &arg in &other_args {
                        self.escape_expr(arg, state, body, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                    if let Some(obs) = obs {
                        obs.mark_attested(&src.text.lits);
                        if use_kind == EvalUse::Discard {
                            obs.escape_origin(&src.text);
                        }
                    }
                    return AbsVal::from_fresh_query(src.text);
                }
                if let Expr::New { args, .. } = body.expr_idx(expr) {
                    for &arg in args.iter() {
                        self.escape_expr(arg, state, body, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                }
                AbsVal::default()
            }
            Expr::Call { .. } | Expr::MethodCall { .. } => {
                self.eval_call(expr, state, body, use_kind, obs)
            }
            Expr::Missing | Expr::Literal(_) => AbsVal::default(),
        }
    }

    fn share_query_if_path(
        &self,
        arg: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        obs: Option<&mut FlowObservations>,
    ) {
        if let Expr::Path(name) = body.expr_idx(arg) {
            let var = fold_lower_per_char(name.as_str());
            self.share_query_var(&var, state, obs);
        }
    }

    fn apply_arg_post_call(
        &self,
        arg: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        can_rebind_byref: bool,
        obs: Option<&mut FlowObservations>,
    ) {
        let Expr::Path(name) = body.expr_idx(arg) else {
            return;
        };
        let var = fold_lower_per_char(name.as_str());
        self.share_query_var(&var, state, obs);
        let rebind = self.arg_rebinding.get(&ExprId::from_idx(arg)).copied();
        if can_rebind_byref && rebind != Some(Rebinding::Cannot) {
            state.vars.remove(&var);
            if state.must_queries.remove(&var) || self.query_typed_vars.contains(&var) {
                state.possibly_rebound.insert(var);
            }
        }
    }

    fn eval_call(
        &self,
        expr: ExprIdx,
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let call_expr = body.expr_idx(expr);
        let is_resolved_builtin = self.is_resolved_builtin_call(expr, body);

        if is_resolved_builtin {
            if let Expr::Call { callee, args } = call_expr {
                if let Expr::Path(name) = body.expr_idx(*callee) {
                    if is_any_of(name, &["СтрЗаменить", "StrReplace"]) {
                        return self.eval_str_replace(args, state, body, use_kind, obs);
                    }
                    if is_any_of(name, &["СтрШаблон", "StrTemplate"]) {
                        return self.eval_str_template(args, state, body, use_kind, obs);
                    }
                    if args.len() == 1
                        && is_any_of(
                            name,
                            &[
                                "ВРег",
                                "Upper",
                                "НРег",
                                "Lower",
                                "СокрЛ",
                                "TrimL",
                                "СокрП",
                                "TrimR",
                                "СокрЛП",
                                "TrimAll",
                            ],
                        )
                    {
                        let src = self.eval_expr(args[0], state, body, EvalUse::ReadValue, obs);
                        if use_kind == EvalUse::Discard {
                            return AbsVal::default();
                        }
                        let const_str = src.text.const_str.as_deref().map(|s| {
                            let folded = if is_any_of(name, &["ВРег", "Upper"]) {
                                s.to_uppercase()
                            } else if is_any_of(name, &["НРег", "Lower"]) {
                                s.to_lowercase()
                            } else if is_any_of(name, &["СокрЛ", "TrimL"]) {
                                s.trim_start().to_owned()
                            } else if is_any_of(name, &["СокрП", "TrimR"]) {
                                s.trim_end().to_owned()
                            } else {
                                s.trim().to_owned()
                            };
                            Arc::from(folded)
                        });
                        return AbsVal::from_text(LitOrigin {
                            lits: src.text.lits,
                            templated: src.text.templated,
                            const_str,
                            must_string: true,
                        });
                    }
                    if args.len() == 1 && is_any_of(name, &["Строка", "String"]) {
                        let arg_val = self.eval_expr(
                            args[0],
                            state,
                            body,
                            EvalUse::ReadValue,
                            obs.as_deref_mut(),
                        );
                        if arg_val.text.must_string {
                            if let Some(obs) = obs {
                                obs.escape_origin(&arg_val.query_text);
                            }
                            return if use_kind == EvalUse::Discard {
                                AbsVal::default()
                            } else {
                                AbsVal::from_text(arg_val.text)
                            };
                        }
                        if let Some(obs) = obs.as_deref_mut() {
                            obs.escape_val(&arg_val);
                        }
                        self.share_query_if_path(args[0], state, body, obs);
                        return AbsVal::default();
                    }
                    if is_any_of(
                        name,
                        &[
                            "СтрДлина",
                            "StrLen",
                            "СтрНайти",
                            "StrFind",
                            "Найти",
                            "Find",
                            "СтрНачинаетсяС",
                            "StrStartsWith",
                            "СтрЗаканчиваетсяНа",
                            "StrEndsWith",
                            "СтрЧислоВхождений",
                            "StrOccurrenceCount",
                            "СтрЧислоСтрок",
                            "StrLineCount",
                            "СтрСравнить",
                            "StrCompare",
                            "ПустаяСтрока",
                            "IsBlankString",
                            "КодСимвола",
                            "CharCode",
                            "ТипЗнч",
                            "TypeOf",
                        ],
                    ) {
                        for &arg in args.iter() {
                            let _ = self.eval_expr(
                                arg,
                                state,
                                body,
                                EvalUse::ReadValue,
                                obs.as_deref_mut(),
                            );
                        }
                        return AbsVal::default();
                    }
                }
            }
        }

        if let Some((receiver, method, args)) = as_method_call(body, call_expr) {
            let receiver_is_query = self.is_query_receiver(receiver, state, body);
            let is_set_param =
                is_any_of(method, &["УстановитьПараметр", "SetParameter"]) && receiver_is_query;
            if is_set_param {
                if !matches!(body.expr_idx(receiver), Expr::Path(_)) {
                    let _ = self.eval_expr(
                        receiver,
                        state,
                        body,
                        EvalUse::ReadValue,
                        obs.as_deref_mut(),
                    );
                }
                for &arg in args.iter() {
                    self.escape_expr(arg, state, body, obs.as_deref_mut());
                    self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                }
                return AbsVal::default();
            }
            if let Expr::Field { base, field } = body.expr_idx(receiver) {
                if is_any_of(field, &["Параметры", "Parameters"])
                    && self.is_query_receiver(*base, state, body)
                {
                    if !matches!(body.expr_idx(*base), Expr::Path(_)) {
                        let _ = self.eval_expr(
                            *base,
                            state,
                            body,
                            EvalUse::Discard,
                            obs.as_deref_mut(),
                        );
                    }
                    for &arg in args.iter() {
                        self.escape_expr(arg, state, body, obs.as_deref_mut());
                        self.share_query_if_path(arg, state, body, obs.as_deref_mut());
                    }
                    return AbsVal::default();
                }
            }
            self.escape_expr(receiver, state, body, obs.as_deref_mut());
            for &arg in args.iter() {
                self.escape_expr(arg, state, body, obs.as_deref_mut());
            }
            self.share_query_if_path(receiver, state, body, obs.as_deref_mut());
            for &arg in args.iter() {
                self.apply_arg_post_call(arg, state, body, true, obs.as_deref_mut());
            }
            self.invalidate_module_vars_on_call(state, obs);
            return AbsVal::default();
        }

        if let Expr::Call { callee, args } = call_expr {
            let is_eval = is_resolved_builtin
                && matches!(
                    body.expr_idx(*callee),
                    Expr::Path(name) if is_any_of(name, &["Вычислить", "Eval"])
                );
            if !matches!(body.expr_idx(*callee), Expr::Path(_)) {
                self.escape_expr(*callee, state, body, obs.as_deref_mut());
            }
            for &arg in args.iter() {
                self.escape_expr(arg, state, body, obs.as_deref_mut());
            }
            for &arg in args.iter() {
                self.apply_arg_post_call(
                    arg,
                    state,
                    body,
                    !is_resolved_builtin,
                    obs.as_deref_mut(),
                );
            }
            if is_eval {
                self.escape_all_scope_vars(state, obs);
            } else if !is_resolved_builtin {
                self.invalidate_module_vars_on_call(state, obs);
            }
        }
        AbsVal::default()
    }

    fn eval_str_replace(
        &self,
        args: &[ExprIdx],
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let src = args
            .first()
            .map(|&a| self.eval_expr(a, state, body, EvalUse::ReadValue, obs.as_deref_mut()))
            .unwrap_or_default();
        let search_arg = args.get(1).map(|&a| {
            let v = self.eval_expr(a, state, body, EvalUse::ReadValue, obs.as_deref_mut());
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            v
        });
        let replace_arg = args.get(2).map(|&a| {
            let v = self.eval_expr(a, state, body, EvalUse::ReadValue, obs.as_deref_mut());
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            v
        });
        for &extra in args.iter().skip(3) {
            self.escape_expr(extra, state, body, obs.as_deref_mut());
        }
        if use_kind == EvalUse::Discard {
            return AbsVal::default();
        }
        if args.len() != 3 {
            return AbsVal::from_text(LitOrigin { must_string: false, ..src.text });
        }

        let needle = search_arg.as_ref().and_then(|v| v.text.const_str.as_deref());
        let rep_exact = replace_arg.as_ref().and_then(|v| v.text.const_str.as_deref());
        let rep_has_lits = replace_arg.as_ref().is_some_and(|v| !v.text.lits.is_empty());

        // Fast no-op checks: empty search needle, identical needle and replacement, or proven
        // absent needle in an exact haystack.
        if needle == Some("")
            || (!rep_has_lits && needle.is_some() && needle == rep_exact)
            || matches!((src.text.const_str.as_deref(), needle), (Some(h), Some(n)) if !h.contains(n))
        {
            return AbsVal::from_text(LitOrigin { must_string: true, ..src.text });
        }

        let folded_const = match (src.text.const_str.as_deref(), needle, rep_exact) {
            (Some(h), Some(n), Some(r)) => {
                bounded_str_replace(h, n, r, MAX_CONST_STR_BYTES).map(Arc::from)
            }
            _ => None,
        };

        let mut passthrough = BitSet::default();
        let mut templated = BitSet::default();
        if let Some(needle_str) = needle {
            for item_idx in src.text.lits.iter() {
                let item = self.tracked_items[item_idx];
                let query_text = self.lit_query_texts[item.lit_idx];
                let scan_cost = query_text
                    .len()
                    .saturating_add(src.text.const_str.as_ref().map_or(0, |s| s.len()));
                if self.charge_scan(scan_cost)
                    && str_replace_touches_like(
                        query_text,
                        item.span,
                        src.text.const_str.as_deref(),
                        needle_str,
                    )
                {
                    if let Some(obs) = obs.as_deref_mut() {
                        obs.mark_substituted_one(item_idx);
                    }
                } else {
                    passthrough.insert(item_idx);
                    if src.text.templated.contains(item_idx) {
                        templated.insert(item_idx);
                    }
                }
            }
        } else {
            passthrough = src.text.lits;
            templated = src.text.templated;
        }

        if let Some(rep) = replace_arg {
            passthrough.union_in_place(&rep.text.lits);
            templated.union_in_place(&rep.text.templated);
        }

        AbsVal::from_text(LitOrigin {
            lits: passthrough,
            templated,
            const_str: folded_const,
            must_string: true,
        })
    }

    fn eval_str_template(
        &self,
        args: &[ExprIdx],
        state: &mut OriginState,
        body: &Body,
        use_kind: EvalUse,
        mut obs: Option<&mut FlowObservations>,
    ) -> AbsVal {
        let src = args
            .first()
            .map(|&a| self.eval_expr(a, state, body, EvalUse::ReadValue, obs.as_deref_mut()))
            .unwrap_or_default();
        let mut val_args: Vec<LitOrigin> = Vec::with_capacity(args.len().saturating_sub(1));
        for &arg in args.iter().skip(1) {
            let v = self.eval_expr(arg, state, body, EvalUse::ReadValue, obs.as_deref_mut());
            if let Some(obs) = obs.as_deref_mut() {
                obs.escape_origin(&v.query_text);
            }
            val_args.push(v.text);
        }
        if use_kind == EvalUse::Discard {
            return AbsVal::default();
        }
        if args.is_empty() || val_args.len() > 10 {
            return AbsVal::from_text(LitOrigin { must_string: false, ..src.text });
        }

        let value_count = val_args.len();
        let mut passthrough = BitSet::default();
        let mut templated = BitSet::default();
        for item_idx in src.text.lits.iter() {
            let item = self.tracked_items[item_idx];
            let query_text = self.lit_query_texts[item.lit_idx];
            let (kw_s, pat_e) =
                (item.span.like_kw_range.0 as usize, item.span.pattern_range.1 as usize);
            let already_templated = src.text.templated.contains(item_idx);
            let substituted = !already_templated
                && self.charge_scan(pat_e.saturating_sub(kw_s))
                && query_text
                    .get(kw_s..pat_e)
                    .is_some_and(|slice| slice_has_str_template_placeholder(slice, value_count));
            if substituted {
                if let Some(obs) = obs.as_deref_mut() {
                    obs.mark_substituted_one(item_idx);
                }
            } else {
                passthrough.insert(item_idx);
                templated.insert(item_idx);
            }
        }
        for v in val_args {
            passthrough.union_in_place(&v.lits);
            templated.union_in_place(&v.templated);
        }

        AbsVal::from_text(LitOrigin {
            lits: passthrough,
            templated,
            const_str: None,
            must_string: true,
        })
    }
}

/// Checks whether replacing `needle` in a query containing `span` overlaps the LIKE keyword or
/// pattern operand (either directly in `query_text`, or in the evolved `const_str` after an
/// earlier edit, concatenation, or `ВРег`/`НРег`).
fn str_replace_touches_like(
    query_text: &str,
    span: SdblLikeSpan,
    src_const: Option<&str>,
    needle: &str,
) -> bool {
    if needle.is_empty() {
        return false;
    }
    let (kw_s, pat_e) = (span.like_kw_range.0 as usize, span.pattern_range.1 as usize);
    let Some(like_slice) = query_text.get(kw_s..pat_e) else {
        return false;
    };
    let overlaps = |hay: &str, range_s: usize, range_e: usize| {
        hay.match_indices(needle).any(|(pos, _)| pos < range_e && pos + needle.len() > range_s)
    };
    if let Some(before) = src_const {
        if before == query_text {
            return overlaps(query_text, kw_s, pat_e);
        }
        if let Some(base) = before.find(query_text) {
            return overlaps(before, base + kw_s, base + pat_e);
        }
        if let Some((like_s, like_e)) = find_like_in_before(before, query_text, kw_s, like_slice) {
            return overlaps(before, like_s, like_e);
        }
    }
    overlaps(query_text, kw_s, pat_e)
}

fn find_like_in_before(
    before: &str,
    query_text: &str,
    kw_s: usize,
    like_slice: &str,
) -> Option<(usize, usize)> {
    let occ_idx = query_text[..kw_s].matches(like_slice).count();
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
    find_pat(like_slice)
        .or_else(|| find_pat(&like_slice.to_lowercase()))
        .or_else(|| find_pat(&like_slice.to_uppercase()))
}

fn const_bool_expr(body: &Body, expr: ExprIdx) -> Option<bool> {
    match body.expr_idx(expr) {
        Expr::Literal(Literal::Bool(b)) => Some(*b),
        Expr::BinaryOp { op: BinaryOp::And, lhs, .. }
            if matches!(body.expr_idx(*lhs), Expr::Literal(Literal::Bool(false))) =>
        {
            Some(false)
        }
        Expr::BinaryOp { op: BinaryOp::Or, lhs, .. }
            if matches!(body.expr_idx(*lhs), Expr::Literal(Literal::Bool(true))) =>
        {
            Some(true)
        }
        _ => None,
    }
}

fn slice_has_str_template_placeholder(slice: &str, value_args: usize) -> bool {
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

fn bounded_str_replace(hay: &str, from: &str, to: &str, max_bytes: usize) -> Option<String> {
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

fn is_trivial_non_raising_stmt(body: &Body, stmt: StmtIdx) -> bool {
    let Stmt::Assign { target, value } = body.stmt_idx(stmt) else {
        return false;
    };
    matches!(body.expr_idx(*target), Expr::Path(_))
        && matches!(body.expr_idx(*value), Expr::Literal(_) | Expr::Path(_))
}

#[derive(Default)]
struct ExcEdges {
    stmts: FxHashSet<StmtId>,
    exprs: FxHashSet<ExprId>,
    loop_vars: FxHashSet<BindingId>,
}

fn collect_exc_edges(cfg: &cfg::ControlFlowGraph) -> ExcEdges {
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

fn collect_query_text_read_bases(body: &Body, base: ExprIdx, out: &mut FxHashSet<String>) {
    match body.expr_idx(base) {
        Expr::Path(name) => {
            out.insert(fold_lower_per_char(name.as_str()));
        }
        Expr::Ternary { then_expr, else_expr, .. } => {
            collect_query_text_read_bases(body, *then_expr, out);
            collect_query_text_read_bases(body, *else_expr, out);
        }
        _ => {}
    }
}

fn collect_expr_paths(
    body: &Body,
    roots: &[ExprIdx],
    visited: &mut FxHashSet<ExprIdx>,
    out: &mut FxHashSet<String>,
) {
    let mut stack: Vec<ExprIdx> = roots.to_vec();
    while let Some(cur) = stack.pop() {
        if !visited.insert(cur) {
            continue;
        }
        match body.expr_idx(cur) {
            Expr::Path(name) => {
                out.insert(fold_lower_per_char(name.as_str()));
            }
            Expr::BinaryOp { lhs, rhs, .. } => {
                stack.push(*lhs);
                stack.push(*rhs);
            }
            Expr::UnaryOp { expr: inner, .. } | Expr::Await { expr: inner } => stack.push(*inner),
            Expr::Ternary { condition, then_expr, else_expr } => {
                stack.push(*condition);
                stack.push(*then_expr);
                stack.push(*else_expr);
            }
            Expr::Call { callee, args } => {
                stack.push(*callee);
                stack.extend(args.iter().copied());
            }
            Expr::MethodCall { receiver, args, .. } => {
                stack.push(*receiver);
                stack.extend(args.iter().copied());
            }
            Expr::Field { base, .. } => stack.push(*base),
            Expr::Index { base, index } => {
                stack.push(*base);
                stack.push(*index);
            }
            Expr::Array(items) | Expr::New { args: items, .. } => {
                stack.extend(items.iter().copied());
            }
            Expr::Literal(_) | Expr::Missing => {}
        }
    }
}

fn collect_loop_stmts(body: &Body, stmts: &[StmtIdx], in_loop: bool, out: &mut FxHashSet<StmtId>) {
    for &stmt_idx in stmts {
        let stmt_id = StmtId::from_idx(stmt_idx);
        if in_loop {
            out.insert(stmt_id);
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                collect_loop_stmts(body, &if_stmt.then_branch, in_loop, out);
                for (_, branch) in &if_stmt.elsif_branches {
                    collect_loop_stmts(body, branch, in_loop, out);
                }
                if let Some(else_branch) = &if_stmt.else_branch {
                    collect_loop_stmts(body, else_branch, in_loop, out);
                }
            }
            Stmt::PreprocIf(p) => {
                collect_loop_stmts(body, &p.then_branch, in_loop, out);
                for (_, _, branch) in &p.elsif_branches {
                    collect_loop_stmts(body, branch, in_loop, out);
                }
                if let Some(else_branch) = &p.else_branch {
                    collect_loop_stmts(body, else_branch, in_loop, out);
                }
            }
            Stmt::While { body: loop_body, .. }
            | Stmt::For { body: loop_body, .. }
            | Stmt::ForEach { body: loop_body, .. } => {
                collect_loop_stmts(body, loop_body, true, out);
            }
            Stmt::Try { body: try_body, except } => {
                collect_loop_stmts(body, try_body, in_loop, out);
                collect_loop_stmts(body, except, in_loop, out);
            }
            _ => {}
        }
    }
}

fn query_constructor_args(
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

fn is_query_type_id(db: &dyn HirDatabase, ty: TypeId) -> bool {
    if projection_of_query_receiver_id(db, ty).is_some() {
        return true;
    }
    if let TypeKind::Union(arms) = db.lookup_type(ty) {
        return !arms.is_empty()
            && arms.iter().all(|&arm| projection_of_query_receiver_id(db, arm).is_some());
    }
    false
}

#[cfg(test)]
mod tests {
    use super::{
        slice_has_str_template_placeholder, str_replace_touches_like, BitSet,
        QueryLiteralFlowFacts, SdblLikeSpan,
    };

    #[test]
    fn sparse_bitset_singletons_and_union_scale_linearly() {
        let mut acc = BitSet::default();
        for i in 0..512 {
            acc.insert(i);
        }
        assert!(acc.contains(0) && acc.contains(255) && acc.contains(511));
        assert!(!acc.contains(512));

        let mut other = BitSet::default();
        other.insert(1024);
        acc.union_in_place(&other);
        assert!(acc.contains(1024));
        assert_eq!(acc.iter().count(), 513);
    }

    #[test]
    fn str_replace_and_template_helpers_match_like_spans() {
        let q = "ВЫБРАТЬ Т.Код ИЗ Справочник.Книги КАК Т ГДЕ Т.Код ПОДОБНО NULL";
        let kw_s = q.find("ПОДОБНО").unwrap() as u32;
        let kw_e = kw_s + "ПОДОБНО".len() as u32;
        let pat_s = q.find("NULL").unwrap() as u32;
        let pat_e = pat_s + "NULL".len() as u32;
        let span = SdblLikeSpan {
            diag_range: (0, pat_e),
            like_kw_range: (kw_s, kw_e),
            pattern_range: (pat_s, pat_e),
        };
        assert!(str_replace_touches_like(q, span, Some(q), "NULL"));
        assert!(str_replace_touches_like(q, span, Some(q), "ПОДОБНО"));
        assert!(!str_replace_touches_like(q, span, Some(q), "Книги"));

        assert!(slice_has_str_template_placeholder("ПОДОБНО &Маска%1", 1));
        assert!(slice_has_str_template_placeholder("ПОДОБНО &Маска%(1)", 1));
        assert!(!slice_has_str_template_placeholder("ПОДОБНО &Маска%%1", 1));
        assert!(!slice_has_str_template_placeholder("ПОДОБНО &Маска%2", 1));

        let facts = QueryLiteralFlowFacts {
            attested_like_ranges: Box::new([(10, 20), (30, 40)]),
            rewritten_like_ranges: Box::new([(30, 40)]),
        };
        assert!(facts.is_like_range_attested(10, 20));
        assert!(!facts.is_like_range_attested(20, 30));
        assert!(facts.is_like_range_rewritten(30, 40));
        assert!(!facts.is_like_range_rewritten(10, 20));
    }
}
