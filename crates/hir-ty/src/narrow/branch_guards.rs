//! Lexical `Если` branch guards and guarded-to-read CFG reachability regions.

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};
use cfg::CfgEdgeType;
use hir_def::body::Body;
use hir_def::hir::Stmt;
use hir_def::{ExprId, IdConversion, Name};
use rustc_hash::FxHashSet;

use super::expr_guards::{path_to, walk_expr_to_read, ExprEvent};
use super::expr_index::{containing_vertex, expr_covers_expr};
use super::{
    arm_set_from_type_id, is_unfilled_witness, recognize_guard_callees, ExprIdx, Guard,
    GuardCallees, StmtIdx,
};

/// Which clause of an `Если` statement proved a [`BranchGuard`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardClause {
    If,
    ElsIf(usize),
}

impl GuardClause {
    fn condition_expr(self, body: &Body, if_stmt: StmtIdx) -> Option<ExprIdx> {
        let Stmt::If(if_stmt) = body.stmt_idx(if_stmt) else {
            return None;
        };
        match self {
            GuardClause::If => Some(if_stmt.condition),
            GuardClause::ElsIf(index) => if_stmt.elsif_branches.get(index).map(|(cond, _)| *cond),
        }
    }
}

/// A guard an enclosing `Если` proves for the statements of one of its branches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchGuard {
    pub guard: Guard,
    /// Polarity this branch gives the condition.
    pub on_true: bool,
    /// The `Если` that proves it. A definition made inside this statement is
    /// not the value the condition tested, so the guard says nothing about it.
    pub if_stmt: StmtIdx,
    /// Which condition clause (`Если` vs `ИначеЕсли[i]`) proved this guard.
    pub guard_clause: GuardClause,
    /// The callees the guard was recognized by; see [`GuardCallees`].
    pub callees: GuardCallees,
}

impl BranchGuard {
    /// The type name the branch proves the guarded variable has exactly: the branch where
    /// `ТипЗнч(Х) = Тип("Т")` holds, or where `ТипЗнч(Х) <> Тип("Т")` does not.
    pub fn exact_type_name(&self) -> Option<&str> {
        match (&self.guard, self.on_true) {
            (Guard::TypeCheck { type_name, .. }, true)
            | (Guard::NotTypeCheck { type_name, .. }, false) => Some(type_name),
            _ => None,
        }
    }
}

/// What a branch guard proves about a candidate type of the variable it guards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardVerdict {
    /// The guard says nothing about this type.
    NoInformation,
    /// Every arm contradicts the guard: the value cannot carry this type here.
    Contradicted,
    /// Part of the type survives the guard.
    Narrowed(TypeId),
}

/// Guards the `Если` statements lexically enclosing `stmt` prove for it.
///
/// Statement-level narrowing is a dataflow ([`super::narrow_query`]) that inference cannot
/// consult, because that query is built on top of inference. What is wanted here is
/// purely syntactic anyway — a branch dominates its own statements — so the facts are
/// read off the `Если` tree directly, the way [`super::refine_by_ternary_guard`] reads the
/// arms of a ternary.
pub fn branch_guards_for_stmt(body: &Body, stmt: hir_def::StmtId) -> Vec<BranchGuard> {
    let mut acc = Vec::new();
    collect_branch_guards(body, body.body_stmts_typed(), stmt.to_idx(), &mut acc);
    acc
}

/// Walks the statement tree towards `target`, recording the guard every `Если`
/// branch on the way proves. Reports whether `target` lives below `stmts`.
fn collect_branch_guards(
    body: &Body,
    stmts: &[StmtIdx],
    target: StmtIdx,
    acc: &mut Vec<BranchGuard>,
) -> bool {
    for &stmt_idx in stmts {
        if stmt_idx == target {
            return true;
        }
        let found = match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => match find_if_branch(body, if_stmt, target, acc) {
                Some(branch) => {
                    push_branch_guards(body, if_stmt, stmt_idx, branch, acc);
                    true
                }
                None => false,
            },
            Stmt::PreprocIf(pre) => {
                collect_branch_guards(body, &pre.then_branch, target, acc)
                    || pre
                        .elsif_branches
                        .iter()
                        .any(|(_, _, branch)| collect_branch_guards(body, branch, target, acc))
                    || pre
                        .else_branch
                        .as_ref()
                        .is_some_and(|branch| collect_branch_guards(body, branch, target, acc))
            }
            Stmt::While { body: inner, .. }
            | Stmt::For { body: inner, .. }
            | Stmt::ForEach { body: inner, .. } => collect_branch_guards(body, inner, target, acc),
            Stmt::Try { body: inner, except } => {
                collect_branch_guards(body, inner, target, acc)
                    || collect_branch_guards(body, except, target, acc)
            }
            _ => false,
        };
        if found {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IfBranch {
    Then,
    ElsIf(usize),
    Else,
}

/// Which branch of `if_stmt` holds `target`. The descent into that branch has
/// already pushed the guards of any nested `Если` onto `acc`.
fn find_if_branch(
    body: &Body,
    if_stmt: &hir_def::hir::IfStmt,
    target: StmtIdx,
    acc: &mut Vec<BranchGuard>,
) -> Option<IfBranch> {
    if collect_branch_guards(body, &if_stmt.then_branch, target, acc) {
        return Some(IfBranch::Then);
    }
    for (index, (_, branch)) in if_stmt.elsif_branches.iter().enumerate() {
        if collect_branch_guards(body, branch, target, acc) {
            return Some(IfBranch::ElsIf(index));
        }
    }
    let else_branch = if_stmt.else_branch.as_ref()?;
    collect_branch_guards(body, else_branch, target, acc).then_some(IfBranch::Else)
}

/// Whether control can enter these statements without passing the condition that
/// guards them.
///
/// A branch dominates its own statements only while `Перейти` cannot land inside
/// it: the CFG draws an edge straight from the jump to the label, so a statement
/// after a label in the branch may be reached on a path where the condition was
/// never evaluated. The tree says nothing about that path, so a branch holding a
/// label proves nothing.
fn contains_label(body: &Body, stmts: &[StmtIdx]) -> bool {
    stmts.iter().any(|&stmt_idx| match body.stmt_idx(stmt_idx) {
        Stmt::Label(_) => true,
        Stmt::If(if_stmt) => {
            contains_label(body, &if_stmt.then_branch)
                || if_stmt.elsif_branches.iter().any(|(_, branch)| contains_label(body, branch))
                || if_stmt.else_branch.as_ref().is_some_and(|branch| contains_label(body, branch))
        }
        Stmt::PreprocIf(pre) => {
            contains_label(body, &pre.then_branch)
                || pre.elsif_branches.iter().any(|(_, _, branch)| contains_label(body, branch))
                || pre.else_branch.as_ref().is_some_and(|branch| contains_label(body, branch))
        }
        Stmt::While { body: inner, .. }
        | Stmt::For { body: inner, .. }
        | Stmt::ForEach { body: inner, .. } => contains_label(body, inner),
        Stmt::Try { body: inner, except } => {
            contains_label(body, inner) || contains_label(body, except)
        }
        _ => false,
    })
}

/// The statements of one branch of an `Если`.
fn branch_stmts(if_stmt: &hir_def::hir::IfStmt, branch: IfBranch) -> &[StmtIdx] {
    match branch {
        IfBranch::Then => &if_stmt.then_branch,
        IfBranch::ElsIf(index) => &if_stmt.elsif_branches[index].1,
        IfBranch::Else => if_stmt.else_branch.as_deref().unwrap_or(&[]),
    }
}

/// The conditions a branch settles, with the polarity that reaches it: every
/// condition written before the branch is false there, the branch's own is true.
fn push_branch_guards(
    body: &Body,
    if_stmt: &hir_def::hir::IfStmt,
    if_stmt_idx: StmtIdx,
    branch: IfBranch,
    acc: &mut Vec<BranchGuard>,
) {
    if contains_label(body, branch_stmts(if_stmt, branch)) {
        return;
    }
    let push = |condition: ExprIdx,
                on_true: bool,
                guard_clause: GuardClause,
                acc: &mut Vec<BranchGuard>| {
        if let Some((guard, callees)) = recognize_guard_callees(condition, body) {
            acc.push(BranchGuard { guard, on_true, if_stmt: if_stmt_idx, guard_clause, callees });
        }
    };
    match branch {
        IfBranch::Then => push(if_stmt.condition, true, GuardClause::If, acc),
        IfBranch::ElsIf(index) => {
            push(if_stmt.condition, false, GuardClause::If, acc);
            for (earlier, (condition, _)) in if_stmt.elsif_branches.iter().enumerate() {
                push(*condition, earlier == index, GuardClause::ElsIf(earlier), acc);
                if earlier == index {
                    break;
                }
            }
        }
        IfBranch::Else => {
            push(if_stmt.condition, false, GuardClause::If, acc);
            for (earlier, (condition, _)) in if_stmt.elsif_branches.iter().enumerate() {
                push(*condition, false, GuardClause::ElsIf(earlier), acc);
            }
        }
    }
}

/// Whether `target` is `root` itself or one of the statements nested in it.
pub fn stmt_covers_stmt(body: &Body, root: StmtIdx, target: StmtIdx) -> bool {
    if root == target {
        return true;
    }
    let covers = |stmts: &[StmtIdx]| stmts.iter().any(|s| stmt_covers_stmt(body, *s, target));
    match body.stmt_idx(root) {
        Stmt::If(if_stmt) => {
            covers(&if_stmt.then_branch)
                || if_stmt.elsif_branches.iter().any(|(_, branch)| covers(branch))
                || if_stmt.else_branch.as_ref().is_some_and(|branch| covers(branch))
        }
        Stmt::PreprocIf(pre) => {
            covers(&pre.then_branch)
                || pre.elsif_branches.iter().any(|(_, _, branch)| covers(branch))
                || pre.else_branch.as_ref().is_some_and(|branch| covers(branch))
        }
        Stmt::While { body: inner, .. }
        | Stmt::For { body: inner, .. }
        | Stmt::ForEach { body: inner, .. } => covers(inner),
        Stmt::Try { body: inner, except } => covers(inner) || covers(except),
        _ => false,
    }
}

/// The executable CFG subgraph between a [`BranchGuard`]'s taken edge and a read site,
/// stopping before any re-evaluation of the guard condition itself.
pub(crate) struct GuardToReadRegion {
    pub(crate) read_node: cfg::NodeIndex,
    pub(crate) read_stmt: Option<StmtIdx>,
    pub(crate) read_root: ExprIdx,
    pub(crate) between: FxHashSet<cfg::NodeIndex>,
    /// True when an executable cycle inside the guarded region can reach `read_node` from itself
    /// without re-evaluating the guard condition (an inner loop inside the branch).
    pub(crate) read_loops_in_guard: bool,
}

impl GuardToReadRegion {
    pub(crate) fn compute(
        body: &Body,
        cfg: &cfg::ControlFlowGraph,
        branch: &BranchGuard,
        read: ExprId,
    ) -> Option<Self> {
        use std::collections::VecDeque;

        let guard_cond = branch.guard_clause.condition_expr(body, branch.if_stmt)?;
        let guard_node = cfg.vertices().find_map(|(node, vertex)| match vertex {
            cfg::CfgVertex::Conditional(v) if v.condition.to_idx() == guard_cond => Some(node),
            _ => None,
        })?;
        let expected_edge =
            if branch.on_true { CfgEdgeType::TrueBranch } else { CfgEdgeType::FalseBranch };

        let mut reachable = FxHashSet::default();
        let mut queue = VecDeque::new();
        for (target, edge) in cfg.outgoing_edges(guard_node) {
            if *edge == expected_edge && target != guard_node && reachable.insert(target) {
                queue.push_back(target);
            }
        }
        while let Some(u) = queue.pop_front() {
            for (v, edge) in cfg.outgoing_edges(u) {
                if edge.is_executable() && v != guard_node && reachable.insert(v) {
                    queue.push_back(v);
                }
            }
        }

        let (read_node, read_stmt, read_root) = containing_vertex(body, cfg, read.to_idx())?;
        if !reachable.contains(&read_node) {
            return None;
        }

        let mut between = FxHashSet::default();
        between.insert(read_node);
        queue.push_back(read_node);
        let mut read_loops_in_guard = false;
        while let Some(v) = queue.pop_front() {
            for (u, edge) in cfg.incoming_edges(v) {
                if !edge.is_executable() || u == guard_node || !reachable.contains(&u) {
                    continue;
                }
                if u == read_node {
                    read_loops_in_guard = true;
                }
                if between.insert(u) {
                    queue.push_back(u);
                }
            }
        }

        Some(Self { read_node, read_stmt, read_root, between, read_loops_in_guard })
    }

    /// Whether a statement-level effect (`Assign` target or `Execute`) at `stmt` can run on an
    /// executable path from the guard to the read without re-testing the guard.
    pub(crate) fn stmt_can_precede_read(
        &self,
        cfg: &cfg::ControlFlowGraph,
        stmt: hir_def::StmtId,
    ) -> bool {
        let Some((node, pos)) = self.between.iter().find_map(|&node| match cfg.vertex(node) {
            Some(cfg::CfgVertex::BasicBlock(bb)) => {
                bb.statements().iter().position(|&s| s == stmt).map(|pos| (node, pos))
            }
            _ => None,
        }) else {
            return false;
        };
        if node != self.read_node || self.read_loops_in_guard {
            return true;
        }
        let Some(cfg::CfgVertex::BasicBlock(bb)) = cfg.vertex(self.read_node) else {
            return true;
        };
        let Some(read_stmt) = self.read_stmt else {
            return true;
        };
        let Some(read_pos) = bb.statements().iter().position(|s| s.to_idx() == read_stmt) else {
            return true;
        };
        pos < read_pos
    }

    /// Whether a call at `point` can execute before `read` without re-testing the guard.
    pub(crate) fn call_can_precede_read(
        &self,
        body: &Body,
        cfg: &cfg::ControlFlowGraph,
        point: hir_def::body::events::EvalPoint,
        call: ExprId,
        read: ExprId,
    ) -> bool {
        use hir_def::body::events::EvalPoint;

        let same_expr_before = || {
            let mut path = Vec::new();
            if !path_to(body, self.read_root, read.to_idx(), &mut path) {
                return !expr_covers_expr(body, call.to_idx(), read.to_idx())
                    && !crate::possible_writes::cannot_write_before_read_in_expr(
                        body,
                        self.read_root,
                        call,
                        read,
                    );
            }
            let mut events = Vec::new();
            let mut all_shadowed = |_: &Name| true;
            walk_expr_to_read(body, &path, &Name::new(""), &mut events, &mut all_shadowed);
            events.into_iter().any(|event| match event {
                ExprEvent::Hazard(node) => expr_covers_expr(body, node, call.to_idx()),
                ExprEvent::Fact(..) => false,
            })
        };
        match point {
            EvalPoint::Stmt(stmt) => {
                let Some((node, pos)) =
                    self.between.iter().find_map(|&node| match cfg.vertex(node) {
                        Some(cfg::CfgVertex::BasicBlock(bb)) => {
                            bb.statements().iter().position(|&s| s == stmt).map(|pos| (node, pos))
                        }
                        _ => None,
                    })
                else {
                    return false;
                };
                if node != self.read_node || self.read_loops_in_guard {
                    return true;
                }
                let Some(cfg::CfgVertex::BasicBlock(bb)) = cfg.vertex(self.read_node) else {
                    return true;
                };
                let Some(read_stmt) = self.read_stmt else {
                    return true;
                };
                let Some(read_pos) = bb.statements().iter().position(|s| s.to_idx() == read_stmt)
                else {
                    return true;
                };
                if pos < read_pos {
                    return true;
                }
                if pos > read_pos {
                    return false;
                }
                // Same statement: a call in a sibling expression root has unspecified order vs
                // `read_root`, while a call in `read_root` follows expression evaluation order.
                if expr_covers_expr(body, self.read_root, call.to_idx()) {
                    same_expr_before()
                } else {
                    true
                }
            }
            EvalPoint::Header(header) => {
                let Some((node, header_root_idx)) =
                    self.between.iter().find_map(|&node| match cfg.vertex(node) {
                        Some(cfg::CfgVertex::Conditional(v)) if v.condition == header => {
                            Some((node, 0usize))
                        }
                        Some(cfg::CfgVertex::WhileHeader(v)) if v.condition == header => {
                            Some((node, 0usize))
                        }
                        Some(cfg::CfgVertex::LoopEntry(v)) => {
                            v.roots().iter().position(|&r| r == header).map(|idx| (node, idx))
                        }
                        _ => None,
                    })
                else {
                    return false;
                };
                if node != self.read_node || self.read_loops_in_guard {
                    return true;
                }
                if let Some(cfg::CfgVertex::LoopEntry(v)) = cfg.vertex(self.read_node) {
                    let Some(read_idx) =
                        v.roots().iter().position(|r| r.to_idx() == self.read_root)
                    else {
                        return true;
                    };
                    if header_root_idx < read_idx {
                        return true;
                    }
                    if header_root_idx > read_idx {
                        return false;
                    }
                }
                same_expr_before()
            }
        }
    }

    /// Whether the `Для` / `Для Каждого` header binding `binding` lies on a path from the guard
    /// to the read without re-testing the guard.
    pub(crate) fn loop_binding_in_region(
        &self,
        cfg: &cfg::ControlFlowGraph,
        binding: hir_def::BindingId,
    ) -> bool {
        self.between.iter().any(|&node| match cfg.vertex(node) {
            Some(cfg::CfgVertex::ForHeader(v)) => v.loop_var == binding,
            Some(cfg::CfgVertex::ForEachHeader(v)) => v.loop_var == binding,
            _ => false,
        })
    }
}

/// What `guard` on the given branch proves about `ty` held by the guarded variable.
///
/// `ТипЗнч(Х) = Тип(…)` deliberately proves nothing here: equality of interned type
/// ids is not a subtyping test across facets, so a mistaken exclusion would hide a
/// real diagnostic rather than a false one. The `Неопределено` family needs no such
/// comparison — an arm either is that type or is not.
pub fn apply_branch_guard(
    db: &dyn TypeKernelDb,
    guard: &Guard,
    on_true: bool,
    ty: TypeId,
) -> GuardVerdict {
    let arms = arm_set_from_type_id(db, ty);
    if arms.is_empty() {
        // `Unknown`/`Any`/`Never` carry no arms: there is nothing to contradict.
        return GuardVerdict::NoInformation;
    }
    let is_undefined = |id: &TypeId| matches!(db.lookup_type(*id), TypeKind::Undefined);
    let survivors: Vec<TypeId> = match (guard, on_true) {
        (Guard::IsUndefined { .. }, true) | (Guard::IsNotUndefined { .. }, false) => {
            arms.iter().copied().filter(is_undefined).collect()
        }
        (Guard::IsUndefined { .. }, false) | (Guard::IsNotUndefined { .. }, true) => {
            arms.iter().copied().filter(|id| !is_undefined(id)).collect()
        }
        (Guard::ValueFilled { .. }, true) => {
            arms.iter().copied().filter(|id| !is_unfilled_witness(db, *id)).collect()
        }
        (Guard::ValueFilled { .. }, false)
        | (Guard::TypeCheck { .. } | Guard::NotTypeCheck { .. }, _) => {
            return GuardVerdict::NoInformation
        }
    };
    if survivors.is_empty() {
        GuardVerdict::Contradicted
    } else if survivors.len() == arms.len() {
        GuardVerdict::NoInformation
    } else {
        GuardVerdict::Narrowed(db.union(survivors))
    }
}
