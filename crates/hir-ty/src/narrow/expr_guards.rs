//! Intra-expression guard refinement (`?(...)`, lazy `И`/`ИЛИ`) and evaluation-order hazards.

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::TypeId;
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, Stmt};
use hir_def::{DefWithBodyId, ExprId, IdConversion, Name};
use rustc_hash::{FxHashMap, FxHashSet};
use vfs::FileId;

use crate::db::HirDatabase;

use super::expr_index::{containing_vertex, expr_covers_expr};
use super::solution::NarrowSolution;
use super::transfer::NarrowingTransfer;
use super::{
    arm_set_from_type_id, fold_name, guard_var, insert_if_informative, is_guard_callee_shadowed,
    is_unshadowed_guard_call, narrowed_arms_type, prefer_refined_base, recognize_unshadowed_guard,
    ExprIdx, Guard, NarrowState, StmtIdx,
};

pub fn narrowed_type_at<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    result: &NarrowSolution,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
) -> Option<TypeId> {
    let cfg = result.cfg();
    let (node, stmt, root) = containing_vertex(body, cfg, expr_idx)?;
    let arms = result.get_arms_at(node, stmt, root, name)?;
    // A CFG vertex spans the whole expression tree: its input still holds the value from before
    // a rebinding call (`Свойство`, by-ref argument, or module-state call) evaluated earlier in
    // the same expression or in a sibling root of the same statement.
    if expr_rebound_before_read(body, stmt, root, expr_idx, name, result) {
        return None;
    }
    narrowed_expr_type(db, body, expr_idx, arms)
}

pub(super) fn narrowed_expr_type<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    body: &Body,
    expr_idx: ExprIdx,
    arms: &[TypeId],
) -> Option<TypeId> {
    let ty = narrowed_arms_type(db, arms);
    if body.is_await_expression(expr_idx) {
        Some(crate::platform_type_name::unwrap_awaited_promise(db, ty))
    } else {
        Some(ty)
    }
}

fn expression_writes_property_output(body: &Body, expr: ExprIdx, name: &Name) -> bool {
    if crate::structure_keys::property_out_arg(body, expr)
        .is_some_and(|(_, output, _)| output.eq_ignore_case(name))
    {
        return true;
    }
    let mut writes = false;
    for_each_expr_child(body, expr, &mut |child| {
        writes |= expression_writes_property_output(body, child, name);
    });
    writes
}

/// Whether `within` contains a non-constructor, non-guard call that may run before `read`
/// (fallback when a converged [`NarrowSolution`] is not available).
pub(crate) fn expr_has_mutating_call_before_read(
    body: &Body,
    within: ExprIdx,
    read: ExprId,
    shadowed_guards: &FxHashSet<Name>,
) -> bool {
    expr_has_matching_call_before_read(body, within, within, read, &|expr| {
        matches!(body.expr_idx(expr), Expr::Call { .. } | Expr::MethodCall { .. })
            && !is_unshadowed_guard_call(body, ExprId::from_idx(expr), shadowed_guards)
    })
}

pub(crate) fn expr_has_matching_call_before_read(
    body: &Body,
    within: ExprIdx,
    node: ExprIdx,
    read: ExprId,
    predicate: &impl Fn(ExprIdx) -> bool,
) -> bool {
    if predicate(node)
        && !expr_covers_expr(body, node, read.to_idx())
        && !crate::possible_writes::cannot_write_before_read_in_expr(
            body,
            within,
            ExprId::from_idx(node),
            read,
        )
    {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, node, &mut |child| {
        if !found {
            found = expr_has_matching_call_before_read(body, within, child, read, predicate);
        }
    });
    found
}

fn expression_holds_rebound_call(
    body: &Body,
    expr: ExprIdx,
    folded_name: &Name,
    rebound_calls: &FxHashMap<ExprIdx, Box<[Name]>>,
) -> bool {
    if rebound_calls.get(&expr).is_some_and(|names| names.iter().any(|n| n == folded_name)) {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, expr, &mut |child| {
        if !found {
            found = expression_holds_rebound_call(body, child, folded_name, rebound_calls);
        }
    });
    found
}

pub(super) fn expression_holds_call_in_set(
    body: &Body,
    expr: ExprIdx,
    calls: &FxHashSet<ExprIdx>,
) -> bool {
    if calls.contains(&expr) {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, expr, &mut |child| {
        if !found {
            found = expression_holds_call_in_set(body, child, calls);
        }
    });
    found
}

pub(super) fn expr_hazard_before_read(
    body: &Body,
    stmt: Option<StmtIdx>,
    root: ExprIdx,
    expr_idx: ExprIdx,
    name: &Name,
    shadowed_guards: &FxHashSet<Name>,
    node_matches: &impl Fn(ExprIdx) -> bool,
) -> bool {
    if let Some(stmt_idx) = stmt {
        let mut sibling_matches = false;
        for_each_stmt_expr_root(body, stmt_idx, &mut |other_root| {
            if !sibling_matches && other_root != root && node_matches(other_root) {
                sibling_matches = true;
            }
        });
        if sibling_matches {
            return true;
        }
    }
    let mut path = Vec::new();
    if !path_to(body, root, expr_idx, &mut path) {
        return false;
    }
    let mut events = Vec::new();
    let mut guard_shadowed = |callee: &Name| is_guard_callee_shadowed(shadowed_guards, callee);
    walk_expr_to_read(body, &path, name, &mut events, &mut guard_shadowed);
    events.into_iter().any(|event| match event {
        ExprEvent::Hazard(node) => node_matches(node),
        ExprEvent::Fact(..) => false,
    })
}

/// Whether a call that may rebind `name` (`Свойство`, by-ref argument, or module-state call)
/// may run before `expr_idx` inside the expression tree `root` or in a sibling expression root
/// of the same statement (whose evaluation order relative to `root` is unspecified).
pub(crate) fn expr_rebound_before_read(
    body: &Body,
    stmt: Option<StmtIdx>,
    root: ExprIdx,
    expr_idx: ExprIdx,
    name: &Name,
    result: &NarrowSolution,
) -> bool {
    expr_rebound_before_read_with(body, stmt, root, expr_idx, name, result, &result.rebound_calls)
}

pub(super) fn expr_rebound_before_read_with(
    body: &Body,
    stmt: Option<StmtIdx>,
    root: ExprIdx,
    expr_idx: ExprIdx,
    name: &Name,
    result: &NarrowSolution,
    rebound_calls: &FxHashMap<ExprIdx, Box<[Name]>>,
) -> bool {
    let folded = fold_name(name);
    let node_rebinds = |node: ExprIdx| {
        (result.syntactic_property_outputs && expression_writes_property_output(body, node, name))
            || (!rebound_calls.is_empty()
                && expression_holds_rebound_call(body, node, &folded, rebound_calls))
    };
    expr_hazard_before_read(
        body,
        stmt,
        root,
        expr_idx,
        name,
        &result.shadowed_guards,
        &node_rebinds,
    )
}

/// Applies guards from enclosing `?(Усл, А, Б)` and lazy `И`/`ИЛИ` expressions to `expr_idx`,
/// cancelling earlier guards (and the incoming CFG narrowing) whenever a call-bearing subtree
/// evaluated before `expr_idx` may have rebound `name`.
#[allow(
    clippy::too_many_arguments,
    reason = "the caller supplies flow/base types and the two predicates directly"
)]
pub(crate) fn refine_by_expr_guards(
    db: &dyn TypeKernelDb,
    body: &Body,
    expr_root: ExprIdx,
    expr_idx: ExprIdx,
    name: &Name,
    flow_ty: TypeId,
    raw_base: TypeId,
    may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    let mut path = Vec::new();
    if !path_to(body, expr_root, expr_idx, &mut path) {
        return flow_ty;
    }
    let mut events = Vec::new();
    walk_expr_to_read(body, &path, name, &mut events, guard_shadowed);
    if events.is_empty() {
        return flow_ty;
    }
    let mut surviving: Vec<(&Guard, bool)> = Vec::new();
    let mut invalidated_input = false;
    for event in events.iter().rev() {
        match event {
            ExprEvent::Fact(guard, holds) => surviving.push((guard, *holds)),
            ExprEvent::Hazard(node) => {
                if may_have_been_rebound(name, *node) {
                    invalidated_input = true;
                    break;
                }
            }
        }
    }
    if invalidated_input && surviving.is_empty() {
        return raw_base;
    }
    let mut refined = if invalidated_input { db.unknown() } else { flow_ty };
    for (guard, holds) in surviving.into_iter().rev() {
        refined = refine_type_by_guard(db, guard, holds, name, refined);
    }
    if body.is_await_expression(expr_idx) {
        crate::platform_type_name::unwrap_awaited_promise(db, refined)
    } else {
        refined
    }
}

/// Finds the outermost expression tree in `body` that holds `expr_idx` (fallback when no
/// [`super::NarrowExprIndex`] is available).
pub(crate) fn containing_expr_root(body: &Body, expr_idx: ExprIdx) -> ExprIdx {
    let mut best_root = expr_idx;
    let mut best_len = 1usize;
    let consider = |root: ExprIdx, best_root: &mut ExprIdx, best_len: &mut usize| {
        let mut path = Vec::new();
        if path_to(body, root, expr_idx, &mut path) && path.len() > *best_len {
            *best_len = path.len();
            *best_root = root;
        }
    };
    for (_, stmt) in body.stmts_iter() {
        match stmt {
            Stmt::Expr(e) => consider(*e, &mut best_root, &mut best_len),
            Stmt::Assign { target, value } => {
                consider(*target, &mut best_root, &mut best_len);
                consider(*value, &mut best_root, &mut best_len);
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(v) = value {
                    consider(*v, &mut best_root, &mut best_len);
                }
            }
            Stmt::Execute { expr } => consider(*expr, &mut best_root, &mut best_len),
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                consider(*event, &mut best_root, &mut best_len);
                consider(*handler, &mut best_root, &mut best_len);
            }
            Stmt::If(if_stmt) => {
                consider(if_stmt.condition, &mut best_root, &mut best_len);
                for (cond, _) in if_stmt.elsif_branches.iter() {
                    consider(*cond, &mut best_root, &mut best_len);
                }
            }
            Stmt::While { condition, .. } => consider(*condition, &mut best_root, &mut best_len),
            Stmt::For { from, to, .. } => {
                consider(*from, &mut best_root, &mut best_len);
                consider(*to, &mut best_root, &mut best_len);
            }
            Stmt::ForEach { collection, .. } => {
                consider(*collection, &mut best_root, &mut best_len);
            }
            _ => {}
        }
    }
    // Unit tests may build expression trees without attaching them to statements.
    if best_root == expr_idx {
        for (id, _) in body.exprs_iter() {
            consider(id.to_idx(), &mut best_root, &mut best_len);
        }
    }
    best_root
}

/// Applies a guard from an enclosing `?(Усл, А, Б)` to an expression sitting in one of its arms.
pub fn refine_by_ternary_guard(
    db: &dyn TypeKernelDb,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
    base: TypeId,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    let root = containing_expr_root(body, expr_idx);
    let mut never_rebound = |_: &Name, _: ExprIdx| false;
    refine_by_expr_guards(
        db,
        body,
        root,
        expr_idx,
        name,
        base,
        base,
        &mut never_rebound,
        guard_shadowed,
    )
}

/// `ty`, the type of `name`, after the branch of `guard` that `on_true` names.
fn refine_type_by_guard(
    db: &dyn TypeKernelDb,
    guard: &Guard,
    on_true: bool,
    name: &Name,
    ty: TypeId,
) -> TypeId {
    let mut base_types = FxHashMap::default();
    base_types.insert(fold_name(name), ty);
    let transfer = NarrowingTransfer::new(db, base_types);
    let mut state = NarrowState::new();
    // `ty` is the type under consideration, not a bootstrap guess, so the state carries it.
    insert_if_informative(&mut state, name, arm_set_from_type_id(db, ty));
    transfer.apply_guard(&mut state, guard, on_true);
    state.get(name).map_or(ty, |arms| narrowed_arms_type(db, arms))
}

/// Applies the guards the earlier operands of lazy `И` / `ИЛИ` (and enclosing ternaries) prove
/// for an expression sitting inside them.
pub fn refine_by_short_circuit_guard(
    db: &dyn TypeKernelDb,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
    base: TypeId,
    may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    let root = containing_expr_root(body, expr_idx);
    refine_by_expr_guards(
        db,
        body,
        root,
        expr_idx,
        name,
        base,
        base,
        may_have_been_rebound,
        guard_shadowed,
    )
}

/// What the walk to a read meets, in the order the platform evaluates it.
pub(super) enum ExprEvent {
    /// A guard an enclosing lazy operand or ternary condition proves when this branch is reached.
    Fact(Guard, bool),
    /// A sub-expression evaluated before (or unordered with) the read that may rebind the name.
    Hazard(ExprIdx),
}

/// The expressions from `root` down to `target`, both included; whether `root` covers it.
pub(super) fn path_to(
    body: &Body,
    root: ExprIdx,
    target: ExprIdx,
    path: &mut Vec<ExprIdx>,
) -> bool {
    path.push(root);
    if root == target {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, root, &mut |child| {
        if !found {
            found = path_to(body, child, target, path);
        }
    });
    if !found {
        path.pop();
    }
    found
}

/// Whether evaluating `expr` can put another value into a name: it holds a call.
fn holds_call(body: &Body, expr: ExprIdx) -> bool {
    if matches!(body.expr_idx(expr), Expr::Call { .. } | Expr::MethodCall { .. } | Expr::New { .. })
    {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, expr, &mut |child| {
        if !found {
            found = holds_call(body, child);
        }
    });
    found
}

fn push_hazard(body: &Body, node: ExprIdx, events: &mut Vec<ExprEvent>) {
    if holds_call(body, node) {
        events.push(ExprEvent::Hazard(node));
    }
}

/// Walks the path from an expression root down to the read in evaluation order, emitting facts
/// from lazy `И`/`ИЛИ` left operands and ternary conditions, and hazards for sub-expressions that
/// may run before (or unordered with) the read.
pub(super) fn walk_expr_to_read(
    body: &Body,
    path: &[ExprIdx],
    name: &Name,
    events: &mut Vec<ExprEvent>,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) {
    let [expr, next, ..] = path else {
        return;
    };
    match body.expr_idx(*expr) {
        Expr::BinaryOp { lhs, rhs, op: op @ (BinaryOp::And | BinaryOp::Or) } => {
            if *next == *rhs {
                operand_events(body, *lhs, *op == BinaryOp::And, name, events, guard_shadowed);
            }
            walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            if *next == *then_expr {
                operand_events(body, *condition, true, name, events, guard_shadowed);
            } else if *next == *else_expr {
                operand_events(body, *condition, false, name, events, guard_shadowed);
            }
            // The opposite branch of `?` never runs on the path to `*next`.
            walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
        }
        Expr::Call { callee, args } => {
            if *next != *callee {
                push_hazard(body, *callee, events);
                // Sibling argument evaluation order is unspecified: any other argument may run first.
                for &arg in args.iter() {
                    if arg != *next {
                        push_hazard(body, arg, events);
                    }
                }
            }
            walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
        }
        Expr::MethodCall { receiver, args, .. } => {
            if *next != *receiver {
                push_hazard(body, *receiver, events);
                for &arg in args.iter() {
                    if arg != *next {
                        push_hazard(body, arg, events);
                    }
                }
            }
            walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
        }
        Expr::New { args, .. } => {
            for &arg in args.iter() {
                if arg != *next {
                    push_hazard(body, arg, events);
                }
            }
            walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
        }
        _ => {
            let mut children = Vec::new();
            for_each_expr_child(body, *expr, &mut |child| children.push(child));
            for child in children {
                if child == *next {
                    walk_expr_to_read(body, &path[1..], name, events, guard_shadowed);
                    return;
                }
                push_hazard(body, child, events);
            }
        }
    }
}

/// What the operand `cond` proves when it evaluates to `truth`, with the hazards inside it, in
/// the order it is evaluated.
fn operand_events(
    body: &Body,
    cond: ExprIdx,
    truth: bool,
    name: &Name,
    events: &mut Vec<ExprEvent>,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) {
    if let Some(guard) = recognize_unshadowed_guard(cond, body, guard_shadowed) {
        if guard_var(&guard).eq_ignore_case(name) {
            events.push(ExprEvent::Fact(guard, truth));
        }
        return;
    }
    if let Expr::BinaryOp { lhs, rhs, op: op @ (BinaryOp::And | BinaryOp::Or) } =
        body.expr_idx(cond)
    {
        let both = if *op == BinaryOp::And { truth } else { !truth };
        if both {
            operand_events(body, *lhs, truth, name, events, guard_shadowed);
            operand_events(body, *rhs, truth, name, events, guard_shadowed);
            return;
        }
    }
    push_hazard(body, cond, events);
}

pub fn narrow_or_base<DB: HirDatabase + ?Sized>(
    db: &DB,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
    expr_id: ExprId,
    base: TypeId,
) -> TypeId {
    if !db.type_narrowing_enabled() {
        return base;
    }
    let Expr::Path(name) = body.expr(expr_id) else {
        return base;
    };
    let Some(result) = db.narrow(file_id, owner) else {
        return base;
    };
    result
        .expr_index()
        .narrowed_type_at(db, &result, body, expr_id.to_idx(), name)
        .map_or(base, |narrowed| prefer_refined_base(db, narrowed, base))
}
