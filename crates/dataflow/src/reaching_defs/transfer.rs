use cfg_types::IdConversion;
use hir_def::{
    body::{events::EvalPoint, Body},
    hir::{Expr, Stmt, StmtIdx},
    BindingId, ExprId, StmtId,
};
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use smol_str::SmolStr;
use stdx::case::fold_lower_per_char;

use super::{
    extract_var_name_from_expr, DefSite, Definition, DefinitionIndex, ReachingDefs,
    ReachingDefsTransfer,
};
use crate::{Lattice, Transfer};

pub(super) type BlockWriteHistory = Vec<(usize, u32, bool)>;

/// Definitions reaching a point along executable paths, or `Unreached` when no
/// executable path gets there. `Unreached` is the neutral element of the join
/// and makes no definitions; an entry reached with nothing is `Reached` with an
/// empty set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Reach {
    Unreached,
    Reached(ReachingDefs),
}

impl Reach {
    pub(super) fn join_in_place(&mut self, other: &Reach) {
        let Reach::Reached(other) = other else { return };
        match self {
            Reach::Unreached => *self = Reach::Reached(other.clone()),
            Reach::Reached(defs) => defs.join_in_place(other),
        }
    }

    fn work_weight(&self) -> usize {
        match self {
            Reach::Unreached => 1,
            Reach::Reached(defs) => defs.work_weight(),
        }
    }
}

/// The state of the executable solver: what leaves a point when it completes,
/// and what leaves it when it fails part way, to a handler. A state entering a
/// point has both parts equal: each point builds its exceptional part from its
/// own input again, so a failure carries the effects of the failing point, not
/// those of every point before it.
///
/// `skipped` is what leaves a `Для Каждого` header when the collection has no
/// further element: the loop then binds nothing, so the variable keeps what it
/// held. Every other point leaves it `Unreached`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExecutableDefs {
    pub(super) normal: Reach,
    pub(super) exceptional: Reach,
    pub(super) skipped: Reach,
}

impl ExecutableDefs {
    pub(super) fn unreached() -> Self {
        Self::entering(Reach::Unreached)
    }

    pub(super) fn entering(reach: Reach) -> Self {
        Self { normal: reach.clone(), exceptional: reach, skipped: Reach::Unreached }
    }
}

impl Lattice for ExecutableDefs {
    fn join(&self, other: &Self) -> Self {
        let mut joined = self.clone();
        joined.join_in_place(other);
        joined
    }

    fn join_in_place(&mut self, other: &Self) {
        self.normal.join_in_place(&other.normal);
        self.exceptional.join_in_place(&other.exceptional);
        self.skipped.join_in_place(&other.skipped);
    }

    fn work_weight(&self) -> usize {
        self.normal
            .work_weight()
            .saturating_add(self.exceptional.work_weight())
            .saturating_add(self.skipped.work_weight())
    }
}

pub(super) struct ExecutableReachingDefsTransfer {
    choices: FxHashMap<hir_def::LocalRange, bool>,
    /// See [`writes_hidden_on_exception_with_work`].
    hidden_on_exception: FxHashSet<StmtId>,
}

/// A raising statement whose ordinary writes must not ride its exception edge:
/// every statement after it in the same region is an assignment that cannot raise,
/// and at least one such statement follows. Once an ordinary write completes,
/// nothing left can enter the handler. A possible write of the statement itself
/// is not covered: the call may write its argument and then raise, and the
/// assignments after it then do not run. A statement with nothing after it is not
/// here — its own failure may come after the write, which the exceptional exit
/// already records.
pub(super) fn writes_hidden_on_exception_with_work(
    body: &Body,
    choices: Option<&FxHashMap<hir_def::LocalRange, bool>>,
    spend: &mut dyn FnMut(usize) -> bool,
) -> Option<FxHashSet<StmtId>> {
    let mut hidden = FxHashSet::default();
    hide_writes_after_safe_tail(body.body_stmts_typed(), body, choices, false, &mut hidden, spend)?;
    Some(hidden)
}

// A selected directive is not a runtime boundary: its tail may start or end
// outside the directive. Keep an undecided directive as an opaque statement.
fn append_compiled_region(
    stmts: &[StmtIdx],
    body: &Body,
    choices: &FxHashMap<hir_def::LocalRange, bool>,
    out: &mut Vec<StmtIdx>,
    spend: &mut dyn FnMut(usize) -> bool,
) -> Option<()> {
    for &stmt in stmts {
        if !spend(1) {
            return None;
        }
        let Stmt::PreprocIf(directive) = body.stmt_idx(stmt) else {
            out.push(stmt);
            continue;
        };
        for branch in directive.branches() {
            if !spend(1) {
                return None;
            }
            if let Some(range) = branch.condition_range {
                match choices.get(&range) {
                    Some(false) => continue,
                    Some(true) => {}
                    None => {
                        out.push(stmt);
                        break;
                    }
                }
            }
            append_compiled_region(branch.stmts, body, choices, out, spend)?;
            break;
        }
    }
    Some(())
}

/// `region_ends_safely` means that once `stmts` completes, nothing that can raise remains.
/// A protected body's own list does not: its last statement may fail after its write.
/// A branch does, when the statement that contains it is followed only by assignments
/// that cannot raise — the last statement of that branch then has the same tail.
fn hide_writes_after_safe_tail(
    stmts: &[StmtIdx],
    body: &Body,
    choices: Option<&FxHashMap<hir_def::LocalRange, bool>>,
    region_ends_safely: bool,
    hidden: &mut FxHashSet<StmtId>,
    spend: &mut dyn FnMut(usize) -> bool,
) -> Option<()> {
    let mut compiled = Vec::new();
    let stmts = if let Some(known) = choices.filter(|choices| !choices.is_empty()) {
        append_compiled_region(stmts, body, known, &mut compiled, spend)?;
        &compiled
    } else {
        stmts
    };
    // A suffix table makes every "is the rest non-raising?" question O(1), so a flat
    // body is scanned linearly instead of rescanning its tail for every statement.
    // The allocation and initialisation are proportional to the region, so they are
    // paid before the vector exists.
    if !spend(stmts.len().saturating_add(1)) {
        return None;
    }
    let mut safe_suffix = vec![true; stmts.len() + 1];
    for position in (0..stmts.len()).rev() {
        if !spend(1) {
            return None;
        }
        safe_suffix[position] =
            safe_suffix[position + 1] && crate::is_non_raising_assignment(body, stmts[position]);
    }

    for (position, &stmt_id) in stmts.iter().enumerate() {
        if !spend(1) {
            return None;
        }
        let later_is_empty = position + 1 == stmts.len();
        let ends_safely_after =
            safe_suffix[position + 1] && (!later_is_empty || region_ends_safely);
        if ends_safely_after && !crate::is_non_raising_assignment(body, stmt_id) {
            hidden.insert(StmtId::from_idx(stmt_id));
        }
        let mut visit = |region: &[StmtIdx], safe| {
            hide_writes_after_safe_tail(region, body, choices, safe, hidden, spend)
        };
        match body.stmt_idx(stmt_id) {
            Stmt::For { body: nested, .. }
            | Stmt::ForEach { body: nested, .. }
            | Stmt::While { body: nested, .. } => visit(nested, false)?,
            Stmt::If(if_stmt) => {
                visit(&if_stmt.then_branch, ends_safely_after)?;
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    visit(branch, ends_safely_after)?;
                }
                if let Some(else_stmts) = &if_stmt.else_branch {
                    visit(else_stmts, ends_safely_after)?;
                }
            }
            // An earlier condition may be undecided even if a later arm
            // is known to match. Its arms still inherit the outer tail.
            Stmt::PreprocIf(directive) if choices.is_some() => {
                for branch in directive.branches() {
                    visit(branch.stmts, ends_safely_after)?;
                }
            }
            Stmt::Try { body: protected, except, .. } => {
                visit(protected, false)?;
                visit(except, ends_safely_after)?;
            }
            _ => {}
        }
    }
    Some(())
}

impl ExecutableReachingDefsTransfer {
    #[cfg(test)]
    pub(super) fn new(body: &Body) -> Self {
        Self::new_with_work(body, None, &mut |_| true)
            .expect("an unlimited work budget cannot exhaust")
    }

    pub(super) fn new_with_work(
        body: &Body,
        choices: Option<FxHashMap<hir_def::LocalRange, bool>>,
        spend: &mut dyn FnMut(usize) -> bool,
    ) -> Option<Self> {
        Some(Self {
            hidden_on_exception: writes_hidden_on_exception_with_work(
                body,
                choices.as_ref(),
                spend,
            )?,
            choices: choices.unwrap_or_default(),
        })
    }

    /// Replaying a block's normal exits does not consult [`Self::hidden_on_exception`]:
    /// that set changes only the exceptional exit.
    pub(super) fn replay() -> Self {
        Self { choices: FxHashMap::default(), hidden_on_exception: FxHashSet::default() }
    }

    /// A point evaluated over the definitions `input`: its possible writes add
    /// to them, and its ordinary writes then replace the definitions of their
    /// names (indexed element writes mutate without killing prior definitions
    /// of the container variable). A failure may come after any possible write
    /// and after the ordinary write itself, so the exceptional exit keeps the
    /// input together with every effect of the point.
    fn evaluate(
        input: &ReachingDefs,
        may_writes: &[u32],
        writes: &[(Option<SmolStr>, u32)],
    ) -> ExecutableDefs {
        let mut normal = input.clone();
        for &idx in may_writes {
            normal.bits.insert(idx as usize);
        }
        let mut exceptional = normal.clone();
        for (killed_name, idx) in writes {
            if let Some(var_name) = killed_name {
                normal.kill(var_name);
            }
            normal.bits.insert(*idx as usize);
            exceptional.bits.insert(*idx as usize);
        }
        ExecutableDefs {
            normal: Reach::Reached(normal),
            exceptional: Reach::Reached(exceptional),
            skipped: Reach::Unreached,
        }
    }

    /// The ordinary writes of a statement: a direct assignment rebinds its
    /// target, an indexed assignment performs a weak update (no kill of prior
    /// definitions), and a declaration gives each declared name its declaration
    /// in place of the entry `Unknown`.
    pub(super) fn stmt_writes(
        stmt_id: StmtId,
        body: &Body,
        def_index: &DefinitionIndex,
    ) -> SmallVec<[(Option<SmolStr>, u32); 1]> {
        let mut writes = SmallVec::new();
        match body.stmt(stmt_id) {
            Stmt::Assign { target, .. } => {
                let target_id = ExprId::from_idx(*target);
                if let Some(var_name) = extract_var_name_from_expr(target_id, body) {
                    let def = Definition::assignment(var_name, stmt_id.into_raw());
                    if let Some(idx) = def_index.get_index(&def) {
                        let killed = (!matches!(body.expr(target_id), Expr::Index { .. }))
                            .then_some(def.var_name);
                        writes.push((killed, idx));
                    }
                }
            }
            Stmt::VarDecl { bindings } => {
                for &binding_id in bindings.iter() {
                    let binding = body.binding_idx(binding_id);
                    let def = Definition::var_decl(&binding.name, BindingId::from_idx(binding_id));
                    if let Some(idx) = def_index.get_index(&def) {
                        writes.push((Some(def.var_name), idx));
                    }
                }
            }
            _ => {}
        }
        writes
    }
}

impl Transfer<ExecutableDefs> for ExecutableReachingDefsTransfer {
    fn transfer_preproc_edge(
        &self,
        condition: hir_def::LocalRange,
        taken: bool,
        state: &mut ExecutableDefs,
    ) {
        if self.choices.get(&condition).is_some_and(|&choice| choice != taken) {
            *state = ExecutableDefs::unreached();
        }
    }

    fn transfer_stmt(
        &self,
        stmt_id: RawIdx,
        state: &ExecutableDefs,
        body: &Body,
    ) -> ExecutableDefs {
        let Reach::Reached(input) = &state.normal else { return ExecutableDefs::unreached() };
        let stmt_id = StmtId::from_raw(stmt_id);
        let def_index = input.def_index();
        let writes = Self::stmt_writes(stmt_id, body, def_index);
        let may = def_index.point_writes(EvalPoint::Stmt(stmt_id));
        // A plain assignment cannot raise, so its exception edge carries nothing.
        // A raising statement followed only by such assignments has completed its
        // ordinary write only when the region can no longer raise, so that write is
        // not on a path into the handler. A possible write of the statement itself
        // may have happened before the statement raised, and the assignments after
        // it then do not run, so that write still reaches the handler.
        if crate::is_non_raising_assignment(body, stmt_id.to_idx()) {
            let mut out = Self::evaluate(input, &[], &writes);
            out.exceptional = Reach::Unreached;
            return out;
        }
        if self.hidden_on_exception.contains(&stmt_id) {
            let mut out = Self::evaluate(input, may, &writes);
            let mut exceptional = input.clone();
            for &idx in may {
                exceptional.bits.insert(idx as usize);
            }
            out.exceptional = Reach::Reached(exceptional);
            return out;
        }
        Self::evaluate(input, may, &writes)
    }

    fn transfer_expr(
        &self,
        expr_id: ExprId,
        state: &ExecutableDefs,
        _body: &Body,
    ) -> ExecutableDefs {
        let Reach::Reached(input) = &state.normal else { return ExecutableDefs::unreached() };
        Self::evaluate(input, input.def_index().point_writes(EvalPoint::Header(expr_id)), &[])
    }

    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut ExecutableDefs, body: &Body) {
        let Reach::Reached(input) = &state.normal else {
            *state = ExecutableDefs::unreached();
            return;
        };
        let def_index = input.def_index();
        let loop_def = def_index.loop_defs.get(&loop_var).copied();
        let writes: SmallVec<[(Option<SmolStr>, u32); 1]> = loop_def
            .map(|idx| {
                (Some(SmolStr::new(fold_lower_per_char(body.binding(loop_var).name.as_str()))), idx)
            })
            .into_iter()
            .collect();
        let mut out = Self::evaluate(input, &[], &writes);
        let for_each = loop_def.is_some_and(|idx| {
            matches!(def_index.get_definition(idx).def_site, DefSite::ForEachLoop(_))
        });
        if for_each {
            out.skipped = Reach::Reached(input.clone());
        }
        *state = out;
    }

    /// An exception edge carries the exceptional exit of its source, the exit
    /// of a `Для Каждого` header without a further element its state before
    /// the binding, any other executable edge the normal exit; an unexecutable
    /// edge carries nothing.
    fn transfer_edge(&self, edge_kind: cfg::CfgEdgeType, state: &ExecutableDefs) -> ExecutableDefs {
        match edge_kind {
            cfg::CfgEdgeType::Unexecutable => ExecutableDefs::unreached(),
            cfg::CfgEdgeType::Exception => ExecutableDefs::entering(state.exceptional.clone()),
            cfg::CfgEdgeType::FalseBranch if state.skipped != Reach::Unreached => {
                ExecutableDefs::entering(state.skipped.clone())
            }
            _ => ExecutableDefs::entering(state.normal.clone()),
        }
    }

    fn follows_possible_failures(&self) -> bool {
        true
    }
}

impl Transfer<ReachingDefs> for ReachingDefsTransfer {
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &ReachingDefs, body: &Body) -> ReachingDefs {
        use cfg_types::StmtId;

        let stmt_id = StmtId::from_raw(stmt_id);

        let mut new_state = state.clone();

        match body.stmt(stmt_id) {
            Stmt::Assign { target, .. } => {
                let target_id = hir_def::ExprId::from_idx(*target);
                if let Some(var_name) = Self::extract_var_name(target_id, body) {
                    let def = Definition::assignment(var_name.clone(), stmt_id.into_raw());
                    if matches!(body.expr(target_id), Expr::Index { .. }) {
                        new_state.insert(&def);
                    } else {
                        new_state.gen_kill(&var_name, &def);
                    }
                }
            }

            Stmt::VarDecl { bindings } => {
                for &binding_id in bindings.iter() {
                    let binding = body.binding_idx(binding_id);
                    let def = Definition::var_decl(&binding.name, BindingId::from_idx(binding_id));
                    new_state.insert(&def);
                }
            }

            Stmt::For { var, .. } => {
                let binding = body.binding_idx(*var);
                let def = Definition::for_loop(&binding.name, BindingId::from_idx(*var));
                new_state.gen_kill(binding.name.as_str(), &def);
            }

            Stmt::ForEach { var, .. } => {
                let binding = body.binding_idx(*var);
                let def = Definition::for_each_loop(&binding.name, BindingId::from_idx(*var));
                new_state.gen_kill(binding.name.as_str(), &def);
            }

            _ => {}
        }

        new_state
    }

    /// The counter of a `Для` holds a value on both edges of the header. The variable of a
    /// `Для Каждого` has no such definition and is bound on the edge into the body, see
    /// [`Transfer::transfer_loop_element_edge`].
    fn transfer_loop_var_bind(&self, loop_var: BindingId, state: &mut ReachingDefs, body: &Body) {
        let def = Definition::for_loop(&body.binding(loop_var).name, loop_var);
        if state.def_index().get_index(&def).is_some() {
            state.gen_kill(&def.var_name, &def);
        }
    }

    fn transfer_loop_element_edge(
        &self,
        loop_var: BindingId,
        state: &mut ReachingDefs,
        body: &Body,
    ) {
        let def = Definition::for_each_loop(&body.binding(loop_var).name, loop_var);
        state.gen_kill(&def.var_name, &def);
    }
}
