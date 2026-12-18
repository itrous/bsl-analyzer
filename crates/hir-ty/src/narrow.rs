use cfg::CfgEdgeType;
use dataflow::{Lattice, Transfer};
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, Literal, Stmt};
use hir_def::{DefWithBodyId, ExprId, IdConversion, MethodIdInput, ModuleId, Name};
use stdx::case::CaseExt;

use bsl_types::builders::Builders;
use bsl_types::facet::DateComponent;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};

use crate::lower::builtin_names::bare_name_to_typeid;
use la_arena::{Idx, RawIdx};
use rustc_hash::{FxHashMap, FxHashSet};
use std::sync::Arc;
use std::time::Instant;
use vfs::FileId;

use crate::db::HirDatabase;

type ExprIdx = Idx<Expr>;
type StmtIdx = Idx<Stmt>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard {
    TypeCheck {
        var: Name,
        type_name: String,
    },

    /// `ТипЗнч(Х) <> Тип("Т")`: the same fact as [`Guard::TypeCheck`] with the branches swapped.
    NotTypeCheck {
        var: Name,
        type_name: String,
    },

    IsUndefined {
        var: Name,
    },

    IsNotUndefined {
        var: Name,
    },

    ValueFilled {
        var: Name,
    },
}

pub fn recognize_guard(expr: ExprIdx, body: &Body) -> Option<Guard> {
    recognize_guard_callees(expr, body).map(|(guard, _)| guard)
}

/// The names a guard is recognized by: callees that are the platform's functions only while no
/// nearer declaration takes the name over. The recognition below is by name alone and has no
/// scope to ask, so the callees are handed to whoever has one.
pub type GuardCallees = Vec<Name>;

/// [`recognize_guard`] together with the callee names the recognition rested on.
pub fn recognize_guard_callees(expr: ExprIdx, body: &Body) -> Option<(Guard, GuardCallees)> {
    match body.expr_idx(expr) {
        Expr::BinaryOp { lhs, rhs, op } => match op {
            BinaryOp::Eq => recognize_eq_guard(*lhs, *rhs, body, false),
            BinaryOp::Neq => recognize_eq_guard(*lhs, *rhs, body, true),
            _ => None,
        },
        Expr::Call { callee, args } => {
            let callee_name = path_name(*callee, body)?;
            if is_value_filled_name(&callee_name) {
                let var = single_path_arg(args, body)?;
                return Some((Guard::ValueFilled { var }, vec![callee_name]));
            }
            None
        }
        _ => None,
    }
}

/// [`recognize_guard`] for a guard whose callees are still the platform's: `shadowed` answers,
/// for a callee as it is written, whether a declaration takes the name over. Such a guard is
/// no guard at all, the way the dataflow's own recognition treats it.
fn recognize_unshadowed_guard(
    expr: ExprIdx,
    body: &Body,
    shadowed: &mut dyn FnMut(&Name) -> bool,
) -> Option<Guard> {
    let (guard, callees) = recognize_guard_callees(expr, body)?;
    if callees.iter().any(&mut *shadowed) {
        return None;
    }
    Some(guard)
}

/// Whether `callee` is among the already folded `shadowed` names, as
/// [`shadowed_guard_callees`] returns them.
pub(crate) fn is_guard_callee_shadowed(shadowed: &FxHashSet<Name>, callee: &Name) -> bool {
    shadowed.contains(&fold_name(callee))
}

fn is_value_filled_name(name: &Name) -> bool {
    name.eq_ignore_case(&Name::new("ЗначениеЗаполнено"))
        || name.eq_ignore_case(&Name::new("ValueIsFilled"))
        || name.eq_ignore_case(&Name::new("ValueFilled"))
}

fn is_type_of_name(name: &Name) -> bool {
    name.eq_ignore_case(&Name::new("ТипЗнч")) || name.eq_ignore_case(&Name::new("TypeOf"))
}

/// The names a call must keep for a guard to be recognized in `body`, as they are written.
/// Asking the scope about them is the caller's business; a body that calls none of them has
/// nothing to ask.
pub(crate) fn guard_callee_names_used(body: &Body) -> Vec<Name> {
    let mut used: Vec<Name> = Vec::new();
    for (_, expr) in body.exprs_iter() {
        let Expr::Call { callee, .. } = expr else {
            continue;
        };
        let Expr::Path(name) = body.expr_idx(*callee) else {
            continue;
        };
        let is_guard_name = is_value_filled_name(name)
            || is_type_of_name(name)
            || crate::method_lookup::is_platform_name(name, "Тип", "Type");
        if is_guard_name && !used.iter().any(|seen| seen.eq_ignore_case(name)) {
            used.push(name.clone());
        }
    }
    used
}

fn recognize_eq_guard(
    lhs: ExprIdx,
    rhs: ExprIdx,
    body: &Body,
    negated: bool,
) -> Option<(Guard, GuardCallees)> {
    if let Some(g) =
        try_type_check(lhs, rhs, body, negated).or_else(|| try_type_check(rhs, lhs, body, negated))
    {
        return Some(g);
    }

    if let Some(var) =
        try_undefined_compare(lhs, rhs, body).or_else(|| try_undefined_compare(rhs, lhs, body))
    {
        let guard =
            if negated { Guard::IsNotUndefined { var } } else { Guard::IsUndefined { var } };
        return Some((guard, Vec::new()));
    }

    None
}

fn try_type_check(
    lhs: ExprIdx,
    rhs: ExprIdx,
    body: &Body,
    negated: bool,
) -> Option<(Guard, GuardCallees)> {
    let (var, type_of) = type_of_arg(lhs, body)?;
    let (type_name, type_ctor) = type_literal_arg(rhs, body)?;
    let guard = if negated {
        Guard::NotTypeCheck { var, type_name }
    } else {
        Guard::TypeCheck { var, type_name }
    };
    Some((guard, vec![type_of, type_ctor]))
}

fn try_undefined_compare(lhs: ExprIdx, rhs: ExprIdx, body: &Body) -> Option<Name> {
    let var = path_name(lhs, body)?;
    match body.expr_idx(rhs) {
        Expr::Literal(Literal::Undefined) => Some(var),
        _ => None,
    }
}

fn type_of_arg(expr: ExprIdx, body: &Body) -> Option<(Name, Name)> {
    let (callee_name, args) = call_parts(expr, body)?;
    if !is_type_of_name(&callee_name) {
        return None;
    }
    Some((single_path_arg(args, body)?, callee_name))
}

fn type_literal_arg(expr: ExprIdx, body: &Body) -> Option<(String, Name)> {
    crate::type_literal::type_ctor_literal(body, expr)
        .map(|(callee, text)| (text.to_owned(), callee.clone()))
}

fn call_parts(expr: ExprIdx, body: &Body) -> Option<(Name, &[ExprIdx])> {
    match body.expr_idx(expr) {
        Expr::Call { callee, args } => {
            let name = path_name(*callee, body)?;
            Some((name, args.as_ref()))
        }
        _ => None,
    }
}

fn path_name(expr: ExprIdx, body: &Body) -> Option<Name> {
    match body.expr_idx(expr) {
        Expr::Path(name) => Some(name.clone()),
        _ => None,
    }
}

fn single_path_arg(args: &[ExprIdx], body: &Body) -> Option<Name> {
    if args.len() != 1 {
        return None;
    }
    path_name(args[0], body)
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NarrowState {
    narrowed: FxHashMap<Name, Box<[TypeId]>>,
    pending_guard: Option<Guard>,
    /// Bottom of the lattice: the state arriving over an unexecutable edge (the
    /// fall-through from a branch every path of which returned or raised).
    /// Joining with it is identity, so `Если Х = Неопределено Тогда Возврат
    /// КонецЕсли` keeps the inverted guard after the block instead of being
    /// diluted by the terminated then-branch.
    unreachable: bool,
}

impl NarrowState {
    pub fn new() -> Self {
        Self::default()
    }

    fn unreachable_bottom() -> Self {
        Self { unreachable: true, ..Self::default() }
    }

    pub fn get(&self, name: &Name) -> Option<&[TypeId]> {
        self.narrowed.get(&fold_name(name)).map(|arms| &arms[..])
    }

    pub fn len(&self) -> usize {
        self.narrowed.len()
    }

    pub fn is_empty(&self) -> bool {
        self.narrowed.is_empty()
    }
}

impl Lattice for NarrowState {
    fn join(&self, other: &Self) -> Self {
        if self.unreachable {
            return NarrowState {
                narrowed: other.narrowed.clone(),
                pending_guard: None,
                unreachable: other.unreachable,
            };
        }
        if other.unreachable {
            return NarrowState {
                narrowed: self.narrowed.clone(),
                pending_guard: None,
                unreachable: false,
            };
        }
        let mut narrowed = FxHashMap::default();
        for (k, arms_self) in &self.narrowed {
            if let Some(arms_other) = other.narrowed.get(k) {
                narrowed.insert(k.clone(), merge_arm_sets(arms_self, arms_other));
            }
        }
        NarrowState { narrowed, pending_guard: None, unreachable: false }
    }
}

/// Who answered a request for the arms a variable carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArmSource {
    /// The dataflow state: the type at this point, authoritative.
    Flow,
    /// The flow-insensitive first occurrence of the name; it may describe another value.
    Bootstrap,
}

pub(crate) struct NarrowingTransfer<'db> {
    db: &'db dyn TypeKernelDb,
    base_types: FxHashMap<Name, TypeId>,
    /// Assignment targets the inference resolved to a property of the global context.
    global_targets: FxHashSet<ExprIdx>,
    /// The names, folded, that a call or `Выполнить` in a statement may write back. A call that
    /// may write the name back changes its value as surely as an assignment does, so the state
    /// must forget it there. Empty when the caller cannot answer, which is the blind behaviour.
    call_rebound: FxHashMap<StmtIdx, Box<[Name]>>,
    /// The same, for the header expressions (`Если`, `Пока`, `Для` conditions and bounds), which
    /// the dataflow evaluates through `transfer_expr` and not through a statement.
    header_rebound: FxHashMap<ExprIdx, Box<[Name]>>,
    /// The guard callees, folded, that a declaration of the module or of the global context takes
    /// over: a call to one is that function, not the platform's, and proves nothing. Empty when
    /// the caller cannot answer, which is the blind behaviour.
    shadowed_guard_callees: FxHashSet<Name>,
}

impl<'db> NarrowingTransfer<'db> {
    pub(crate) fn new(db: &'db dyn TypeKernelDb, base_types: FxHashMap<Name, TypeId>) -> Self {
        Self {
            db,
            base_types,
            global_targets: FxHashSet::default(),
            call_rebound: FxHashMap::default(),
            header_rebound: FxHashMap::default(),
            shadowed_guard_callees: FxHashSet::default(),
        }
    }

    fn with_shadowed_guard_callees(mut self, shadowed: FxHashSet<Name>) -> Self {
        self.shadowed_guard_callees = shadowed;
        self
    }

    fn with_call_rebound(mut self, call_rebound: CallRebound) -> Self {
        self.call_rebound = call_rebound.stmts;
        self.header_rebound = call_rebound.headers;
        self
    }

    fn with_global_targets(mut self, global_targets: FxHashSet<ExprIdx>) -> Self {
        self.global_targets = global_targets;
        self
    }

    fn forget_property_outputs(body: &Body, expr: ExprIdx, state: &mut NarrowState) {
        for_each_expr_child(body, expr, &mut |child| {
            Self::forget_property_outputs(body, child, state);
        });
        if let Some((_, output, _)) = crate::structure_keys::property_out_arg(body, expr) {
            state.narrowed.remove(&fold_name(output));
        }
    }

    fn apply_guard(&self, state: &mut NarrowState, guard: &Guard, on_true: bool) {
        match guard {
            Guard::TypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, on_true);
            }
            Guard::NotTypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, !on_true);
            }
            Guard::IsUndefined { var } => {
                let arms = if on_true {
                    arm_set_from_type_id(self.db, self.db.undefined())
                } else {
                    self.complement_of(state, var, self.db.undefined())
                };
                insert_if_informative(state, var, arms);
            }
            Guard::IsNotUndefined { var } => {
                let arms = if on_true {
                    self.complement_of(state, var, self.db.undefined())
                } else {
                    arm_set_from_type_id(self.db, self.db.undefined())
                };
                insert_if_informative(state, var, arms);
            }
            Guard::ValueFilled { var } => {
                if on_true {
                    let Some((current, _)) = self.current_arms(state, var) else {
                        return;
                    };
                    let residual = ty_difference_unfilled_witnesses(self.db, &current);
                    if *residual != *current {
                        insert_if_informative(state, var, residual);
                    }
                }
            }
        }
    }

    /// `holds`: the branch is the one where `ТипЗнч(var)` IS the named type.
    fn apply_type_check(&self, state: &mut NarrowState, var: &Name, type_name: &str, holds: bool) {
        let Some(matched) = checked_type_by_name(self.db, type_name) else {
            // A name nothing resolves is a gap, and a gap must never surface as the stale type
            // the variable carried before the check. Where the value IS that type it is of no
            // known type; where it is NOT, the excluded type is unknown too, so nothing can be
            // subtracted and the type before the check is what is left.
            if holds {
                state.narrowed.insert(fold_name(var), unknown_arms());
            }
            return;
        };
        let arms = if holds {
            let confirmed = self
                .current_arms(state, var)
                .map(|(current, _)| confirmed_arms(self.db, &current, matched))
                .unwrap_or_default();
            if confirmed.is_empty() {
                self.refine_matched_with_base(matched, var)
            } else {
                confirmed
            }
        } else {
            self.complement_of(state, var, matched)
        };
        insert_if_informative(state, var, arms);
    }

    fn refine_matched_with_base(&self, matched: TypeId, var: &Name) -> Box<[TypeId]> {
        if !is_array_kind(self.db, matched) {
            return arm_set_from_type_id(self.db, matched);
        }
        let Some(&base) = self.base_types.get(&fold_name(var)) else {
            return arm_set_from_type_id(self.db, matched);
        };
        match self.db.lookup_type(base) {
            TypeKind::Array(_) => arm_set_from_type_id(self.db, base),
            TypeKind::Union(members) => {
                let array_arms: Vec<TypeId> =
                    members.iter().copied().filter(|id| is_array_kind(self.db, *id)).collect();
                if array_arms.is_empty() {
                    arm_set_from_type_id(self.db, matched)
                } else {
                    normalize_arms(self.db, array_arms)
                }
            }
            _ => arm_set_from_type_id(self.db, matched),
        }
    }

    /// The type `var` carries at this point, with the source that answered: the flow-sensitive
    /// arm set when the state holds one, and the first-occurrence base only when it does not.
    ///
    /// Reading the base where the state has an answer resurrects arms an earlier check already
    /// ruled out.
    fn current_arms(&self, state: &NarrowState, var: &Name) -> Option<(Box<[TypeId]>, ArmSource)> {
        let folded = fold_name(var);
        if let Some(arms) = state.narrowed.get(&folded) {
            return Some((arms.clone(), ArmSource::Flow));
        }
        let &base = self.base_types.get(&folded)?;
        Some((arm_set_from_type_id(self.db, base), ArmSource::Bootstrap))
    }

    /// What is left of `var` once `matched` is excluded.
    ///
    /// A flow-sensitive set that does not carry `matched` stays as it is. A bootstrap set that
    /// does not carry it describes some other value of the name, so the check proves nothing
    /// about it and the answer is empty, i.e. uninformative.
    fn complement_of(&self, state: &NarrowState, var: &Name, matched: TypeId) -> Box<[TypeId]> {
        let Some((arms, source)) = self.current_arms(state, var) else {
            return Box::new([]);
        };
        if is_unknown_arms(&arms) {
            return unknown_arms();
        }
        let array_check = is_array_kind(self.db, matched);
        let carries_matched = arms.iter().any(|arm| {
            if array_check {
                is_array_kind(self.db, *arm)
            } else {
                is_same_runtime_type(self.db, *arm, matched)
            }
        });
        if source == ArmSource::Bootstrap && !carries_matched {
            return Box::new([]);
        }
        if array_check {
            ty_difference_array_aware(self.db, &arms)
        } else {
            ty_difference(self.db, &arms, matched)
        }
    }

    fn infer_rhs_type(&self, value: ExprIdx, state: &NarrowState, body: &Body) -> Box<[TypeId]> {
        match body.expr_idx(value) {
            Expr::Literal(lit) => {
                let id = match lit {
                    Literal::Number(_) => self.db.number(None, None),
                    Literal::String(_) => self.db.string(None, false),
                    Literal::Date(_) => self.db.date(DateComponent::DateTime),
                    Literal::Bool(_) => self.db.boolean(),
                    Literal::Undefined => self.db.undefined(),
                    Literal::Null => self.db.null(),
                };
                arm_set_from_type_id(self.db, id)
            }
            Expr::Path(name) => {
                let folded = fold_name(name);
                if let Some(arms) = state.narrowed.get(&folded) {
                    arms.clone()
                } else if let Some(&base) = self.base_types.get(&folded) {
                    arm_set_from_type_id(self.db, base)
                } else {
                    Box::new([])
                }
            }
            _ => Box::new([]),
        }
    }
}

impl Transfer<NarrowState> for NarrowingTransfer<'_> {
    /// The narrowing follows a local: an assignment to a name the body does not bind writes to a
    /// property of the global context and rebinds nothing, so the narrowing must not follow it.
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &NarrowState, body: &Body) -> NarrowState {
        let mut new_state = state.clone();
        let stmt_idx: StmtIdx = Idx::from_raw(stmt_id);
        for_each_stmt_expr_root(body, stmt_idx, &mut |expr| {
            Self::forget_property_outputs(body, expr, &mut new_state);
        });
        if let Some(names) = self.call_rebound.get(&stmt_idx) {
            for name in names.iter() {
                new_state.narrowed.remove(name);
            }
        }
        if let Stmt::Assign { target, value } = body.stmt_idx(stmt_idx) {
            if let Expr::Path(name) = body.expr_idx(*target) {
                if self.global_targets.contains(target) {
                    return new_state;
                }
                let new_arms = self.infer_rhs_type(*value, &new_state, body);
                let folded = fold_name(name);
                let copies_unknown = matches!(
                    body.expr_idx(*value),
                    Expr::Path(source)
                        if new_state.narrowed.get(&fold_name(source)).is_some_and(|arms| is_unknown_arms(arms))
                );
                if copies_unknown {
                    new_state.narrowed.insert(folded, unknown_arms());
                } else if new_arms.is_empty() {
                    new_state.narrowed.remove(&folded);
                } else {
                    new_state.narrowed.insert(folded, new_arms);
                }
            }
        }
        new_state
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &NarrowState, body: &Body) -> NarrowState {
        let mut new_state = state.clone();
        Self::forget_property_outputs(body, expr_id.to_idx(), &mut new_state);
        if let Some(names) = self.header_rebound.get(&expr_id.to_idx()) {
            for name in names.iter() {
                new_state.narrowed.remove(name);
            }
        }
        new_state.pending_guard = recognize_guard_callees(expr_id.to_idx(), body)
            .filter(|(_, callees)| {
                !callees
                    .iter()
                    .any(|callee| self.shadowed_guard_callees.contains(&fold_name(callee)))
            })
            .map(|(guard, _)| guard);
        new_state
    }

    fn transfer_edge(&self, edge_kind: CfgEdgeType, state: &NarrowState) -> NarrowState {
        if !edge_kind.is_executable() {
            return NarrowState::unreachable_bottom();
        }
        let mut new_state = state.clone();
        new_state.unreachable = false;
        let pending = new_state.pending_guard.take();
        match (edge_kind, pending) {
            (CfgEdgeType::TrueBranch, Some(g)) => self.apply_guard(&mut new_state, &g, true),
            (CfgEdgeType::FalseBranch, Some(g)) => self.apply_guard(&mut new_state, &g, false),
            _ => {}
        }
        new_state
    }
}

/// The arm set of a variable known to be of no known type here.
///
/// A tracked variable with no arm at all is not "no information" (that is an absent key): the
/// branch fixed its type to one the analysis cannot name, and the type it carried before the
/// check must not be read as its type any more.
fn unknown_arms() -> Box<[TypeId]> {
    Box::new([])
}

fn is_unknown_arms(arms: &[TypeId]) -> bool {
    arms.is_empty()
}

/// The type a `Тип("Имя")` literal names, or `None` when the name is a gap in resolution.
///
/// A name the platform, the configuration and the curated tables do not recognise lowers to
/// `Unknown`, and a bare metadata-kind spelling lowers to `Any`; neither names one type a value
/// could be checked to have, so both are gaps rather than types.
pub(crate) fn checked_type_by_name(db: &dyn TypeKernelDb, name: &str) -> Option<TypeId> {
    let name = name.trim();
    let builtin = bare_name_to_typeid(db, name);
    let id = if builtin != db.unknown() {
        builtin
    } else {
        crate::lower::type_string::lower_constructed_type_name_typeid(db, name)
    };
    (!matches!(db.lookup_type(id), TypeKind::Unknown | TypeKind::Never | TypeKind::Any))
        .then_some(id)
}

fn insert_if_informative(state: &mut NarrowState, var: &Name, arms: Box<[TypeId]>) {
    if !arms.is_empty() {
        state.narrowed.insert(fold_name(var), arms);
    }
}

fn arm_set_from_type_id(db: &dyn TypeKernelDb, id: TypeId) -> Box<[TypeId]> {
    let arms: Vec<TypeId> = match db.lookup_type(id) {
        TypeKind::Union(members) => members.iter().copied().collect(),
        TypeKind::Unknown | TypeKind::Never | TypeKind::Any => Vec::new(),
        _ => vec![id],
    };
    normalize_arms(db, arms)
}

fn normalize_arms(db: &dyn TypeKernelDb, arms: Vec<TypeId>) -> Box<[TypeId]> {
    let mut arms: Vec<TypeId> = arms
        .into_iter()
        .filter(|id| {
            !matches!(db.lookup_type(*id), TypeKind::Unknown | TypeKind::Never | TypeKind::Any)
        })
        .collect();
    arms.sort_by_key(|id| id.raw());
    arms.dedup();
    arms.into_boxed_slice()
}

fn merge_arm_sets(a: &[TypeId], b: &[TypeId]) -> Box<[TypeId]> {
    // A path on which the variable is of no known type leaves the join unknown: the arms of the
    // other path would read as a precise type the first path never promised.
    if is_unknown_arms(a) || is_unknown_arms(b) {
        return unknown_arms();
    }
    let mut merged: Vec<TypeId> = Vec::with_capacity(a.len() + b.len());
    merged.extend_from_slice(a);
    merged.extend_from_slice(b);
    merged.sort_by_key(|id| id.raw());
    merged.dedup();
    merged.into_boxed_slice()
}

fn is_array_kind(db: &dyn TypeKernelDb, id: TypeId) -> bool {
    matches!(db.lookup_type(id), TypeKind::Array(_))
}

fn fold_name(n: &Name) -> Name {
    Name::new(&n.as_str().fold_lower())
}

/// Whether a check proving `proven` proves the value is exactly `candidate`.
///
/// This is not assignability: `Null` flows into every reference, `Never` into everything, and a
/// metadata reference into anything, none of which a type check proves. A platform object and a
/// refinement of it (a query result carrying its columns) are the same runtime type, and that is
/// what the platform name settles.
pub(crate) fn is_same_runtime_type(
    db: &dyn TypeKernelDb,
    candidate: TypeId,
    proven: TypeId,
) -> bool {
    if candidate == proven {
        return true;
    }
    let (Some(own), Some(other)) = (
        crate::method_lookup::platform_type_key_id(db, candidate),
        crate::method_lookup::platform_type_key_id(db, proven),
    ) else {
        return false;
    };
    stdx::case::eq_ignore_case(&own, &other)
}

/// The arms of `arms` that a check proving `proven` leaves standing; empty when none does.
pub(crate) fn confirmed_arms(
    db: &dyn TypeKernelDb,
    arms: &[TypeId],
    proven: TypeId,
) -> Box<[TypeId]> {
    let kept: Vec<TypeId> =
        arms.iter().copied().filter(|arm| is_same_runtime_type(db, *arm, proven)).collect();
    normalize_arms(db, kept)
}

/// `arms` without `matched`; an arm set that does not carry it is returned as it is, since
/// there is nothing to subtract.
fn ty_difference(db: &dyn TypeKernelDb, arms: &[TypeId], matched: TypeId) -> Box<[TypeId]> {
    let remaining: Vec<TypeId> =
        arms.iter().copied().filter(|m| !is_same_runtime_type(db, *m, matched)).collect();
    normalize_arms(db, remaining)
}

fn ty_difference_unfilled_witnesses(db: &dyn TypeKernelDb, arms: &[TypeId]) -> Box<[TypeId]> {
    let remaining: Vec<TypeId> =
        arms.iter().copied().filter(|m| !is_unfilled_witness(db, *m)).collect();
    normalize_arms(db, remaining)
}

fn is_unfilled_witness(db: &dyn TypeKernelDb, id: TypeId) -> bool {
    matches!(db.lookup_type(id), TypeKind::Undefined | TypeKind::Null)
}

fn ty_difference_array_aware(db: &dyn TypeKernelDb, arms: &[TypeId]) -> Box<[TypeId]> {
    let remaining: Vec<TypeId> = arms.iter().copied().filter(|m| !is_array_kind(db, *m)).collect();
    normalize_arms(db, remaining)
}

/// The narrowing of one body: the per-block dataflow result together with the state at the
/// entry of the statements the block states do not describe.
///
/// A basic block has a single entry state, so a read that stands after an assignment of the
/// same block would see the type from before it. The states at the statements are computed
/// once here, by folding the transfer function over each block, and the readers take them
/// from the result instead of replaying the block per lookup (a straight-line body is one
/// block, and the readers are called per expression).
///
/// A statement gets a recorded state only when the fold has changed the state before it,
/// that is when the state there differs from the block entry. A statement every predecessor
/// of which in the block left the state alone shares the block entry state and costs
/// nothing, so in ordinary code, where most statements do not touch a narrowed name, the map
/// stays small.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrowSolution {
    result: dataflow::DataflowResult<NarrowState>,
    statement_entry: FxHashMap<StmtIdx, NarrowState>,
}

impl NarrowSolution {
    fn new(
        transfer: &NarrowingTransfer<'_>,
        body: &Body,
        result: dataflow::DataflowResult<NarrowState>,
    ) -> Self {
        let mut statement_entry = FxHashMap::default();
        for (node, vertex) in result.cfg().vertices() {
            let cfg::CfgVertex::BasicBlock(block) = vertex else {
                continue;
            };
            let Some(block_in) = result.block_in(node) else {
                continue;
            };
            let mut state = block_in.clone();
            for &stmt_id in block.statements() {
                if state != *block_in {
                    statement_entry.insert(stmt_id.to_idx(), state.clone());
                }
                transfer.transfer_stmt_in_place(stmt_id.into_raw(), &mut state, body);
            }
        }
        Self { result, statement_entry }
    }

    /// The state a read standing in `stmt` of the block `vertex` sees: the state at the entry
    /// of the statement when it differs from the block entry, else the block entry.
    fn state_at(&self, vertex: cfg::NodeIndex, stmt: Option<StmtIdx>) -> Option<&NarrowState> {
        stmt.and_then(|stmt| self.statement_entry.get(&stmt))
            .or_else(|| self.result.block_in(vertex))
    }

    /// How many statements carry a state of their own, as opposed to sharing the entry
    /// state of their block.
    pub fn recorded_statement_states(&self) -> usize {
        self.statement_entry.len()
    }
}

impl std::ops::Deref for NarrowSolution {
    type Target = dataflow::DataflowResult<NarrowState>;

    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

/// Narrowing over `body` along `cfg`, the graph its caller holds for it.
pub fn narrow_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    cfg: Arc<cfg::ControlFlowGraph>,
    base_types: FxHashMap<Name, TypeId>,
) -> Option<NarrowSolution> {
    let fold_transfer = NarrowingTransfer::new(db, base_types.clone());
    let mut solver =
        dataflow::DataflowSolver::new(cfg, body.clone(), NarrowingTransfer::new(db, base_types));
    solver.set_bottom_factory(NarrowState::new);
    let result = solver.solve()?;
    Some(NarrowSolution::new(&fold_transfer, body, result))
}

pub fn narrow_query(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
) -> Option<Arc<NarrowSolution>> {
    let _span = tracing::info_span!("narrow_query", ?file_id, ?owner).entered();
    let total_start = Instant::now();

    let resolve_start = Instant::now();
    let module_id = ModuleId { file_id };
    // A method's body and graph come from its own memos: reading the file
    // fold here would tie every caller keyed by the method to the whole file.
    let method_body;
    let module_bodies;
    let (body_arc, cfg): (&Arc<Body>, _) = match owner {
        DefWithBodyId::ModuleCode => {
            module_bodies = db.module_bodies(module_id);
            (module_bodies.module_code_arc()?, db.module_code_cfg(file_id))
        }
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: module_id, local_id };
            db.interface_method(method)?;
            let input = MethodIdInput::new(db, method);
            method_body = db.method_body(input);
            (&method_body, db.method_cfg(input))
        }
    };
    let body: &Body = body_arc;
    let resolve_ns = resolve_start.elapsed().as_nanos();

    let infer_start = Instant::now();
    let infer_routed = crate::infer::infer_owner(db, file_id, owner);
    let per_body_types = Some(infer_routed.expr_types());
    let infer_ns = infer_start.elapsed().as_nanos();

    let base_types_start = Instant::now();
    let base_types = build_base_types_for_body(db, body, per_body_types);
    let base_types_ns = base_types_start.elapsed().as_nanos();

    let body_clone_start = Instant::now();
    let body_owned = body.clone();
    let body_clone_ns = body_clone_start.elapsed().as_nanos();

    let solve_start = Instant::now();
    let global_targets = global_property_targets(&infer_routed);
    let call_rebound = call_rebound_names(db, file_id, owner, body_arc, &infer_routed);
    let shadowed_guard_callees = shadowed_guard_callees(db, file_id, owner, body);
    let fold_transfer = NarrowingTransfer::new(db, base_types.clone())
        .with_global_targets(global_targets.clone())
        .with_call_rebound(call_rebound.clone())
        .with_shadowed_guard_callees(shadowed_guard_callees.clone());
    let mut solver = dataflow::DataflowSolver::new(
        cfg,
        body_owned,
        NarrowingTransfer::new(db, base_types)
            .with_global_targets(global_targets)
            .with_call_rebound(call_rebound)
            .with_shadowed_guard_callees(shadowed_guard_callees),
    );
    solver.set_bottom_factory(NarrowState::new);
    let solved = solver.solve().map(|result| NarrowSolution::new(&fold_transfer, body, result));
    let solve_ns = solve_start.elapsed().as_nanos();

    let stages = NarrowQueryStages {
        total_ns: total_start.elapsed().as_nanos(),
        resolve_ns,
        infer_ns,
        base_types_ns,
        body_clone_ns,
        solve_ns,
    };
    log_narrow_query_stages(owner, &stages);

    Some(Arc::new(solved?))
}

struct NarrowQueryStages {
    total_ns: u128,
    resolve_ns: u128,
    infer_ns: u128,
    base_types_ns: u128,
    body_clone_ns: u128,
    solve_ns: u128,
}

fn log_narrow_query_stages(owner: DefWithBodyId, stages: &NarrowQueryStages) {
    const SLOW_NS: u128 = 20_000_000;
    if stages.total_ns < SLOW_NS {
        return;
    }
    let to_us = |ns: u128| (ns / 1_000) as u64;
    tracing::info!(
        owner = ?owner,
        total_us = to_us(stages.total_ns),
        resolve_us = to_us(stages.resolve_ns),
        infer_us = to_us(stages.infer_ns),
        base_types_us = to_us(stages.base_types_ns),
        body_clone_us = to_us(stages.body_clone_ns),
        solve_us = to_us(stages.solve_ns),
        "narrow_query stages",
    );
}

/// The guard callees of `body`, folded, that a declaration takes over from the platform.
///
/// The question is the inference's own, so the answer is the one it gives for every other call
/// of the same name; a body calling none of the guard names does not start it.
pub(crate) fn shadowed_guard_callees(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
) -> FxHashSet<Name> {
    let used = guard_callee_names_used(body);
    if used.is_empty() {
        return FxHashSet::default();
    }
    crate::infer::shadowed_call_names(db, file_id, owner, &used).iter().map(fold_name).collect()
}

/// The assignment targets the inference refused as writes to a property of the global context.
///
/// The write diagnostic is the inference's own verdict on the statement (the one that also keeps
/// hover on the collection), so the narrowing and the type shown for the name agree on whether
/// the name is rebound.
fn global_property_targets(inferred: &crate::infer::InferOwnerResult) -> FxHashSet<ExprIdx> {
    inferred
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| match diagnostic {
            crate::infer::InferenceDiagnostic::GlobalPropertyNotWritable { lhs, .. } => {
                Some(lhs.to_idx())
            }
            _ => None,
        })
        .collect()
}

/// The names a call, or `Выполнить`, may write back, by the place that evaluates it.
#[derive(Default, Clone)]
struct CallRebound {
    /// Per statement, for the expressions a statement evaluates itself.
    stmts: FxHashMap<StmtIdx, Box<[Name]>>,
    /// Per header expression: the condition of `Если`, `ИначеЕсли` and `Пока`, the bounds of
    /// `Для`, the collection of `Для Каждого`.
    headers: FxHashMap<ExprIdx, Box<[Name]>>,
}

/// The names a call in each evaluation point, or `Выполнить`, may write back.
///
/// The verdict is `possible_writes::rebinding`, the one inference and the argument diagnostics
/// ask: a `Знач` parameter and a constructor argument are not writes. The reaching definitions are
/// the executable solution, the one the inference and the argument diagnostics read, so the three
/// readers agree on which writes exist. Without it nothing can be enumerated and the answer is
/// empty.
fn call_rebound_names(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Arc<Body>,
    inferred: &crate::infer::InferOwnerResult,
) -> CallRebound {
    use crate::body_flow::BodyFlow;
    use crate::possible_writes::{rebinding, Rebinding};
    use hir_def::body::events::EvalPoint;

    let flow = match owner {
        DefWithBodyId::ModuleCode => BodyFlow::for_module_code(db, file_id, body),
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: ModuleId { file_id }, local_id };
            BodyFlow::for_method(db, MethodIdInput::new(db, method), body)
        }
    };
    let Some(defs) = flow.executable_reaching_defs(db) else {
        return CallRebound::default();
    };
    let bindings = inferred.call_arg_bindings();
    let names_at = |point: EvalPoint| -> Box<[Name]> {
        defs.writes_at_point(point)
            .filter(|def| {
                rebinding(db, body, bindings, &defs, def)
                    .is_some_and(|rebinding| rebinding != Rebinding::Cannot)
            })
            .map(|def| Name::new(&def.var_name))
            .collect()
    };
    let mut rebound = CallRebound::default();
    for events in defs.events().stmts() {
        let names = names_at(EvalPoint::Stmt(events.stmt));
        if !names.is_empty() {
            rebound.stmts.insert(events.stmt.to_idx(), names);
        }
        for root in events.roots.iter() {
            if !matches!(root.point, EvalPoint::Header(_)) {
                continue;
            }
            let names = names_at(root.point);
            if !names.is_empty() {
                rebound.headers.insert(root.root.to_idx(), names);
            }
        }
    }
    rebound
}

/// The first typed occurrence of each name: a flow-insensitive bootstrap the flow state overrides.
///
/// An occurrence typed `Unknown` is skipped. For a local that is first assigned, the first
/// `Expr::Path` is the assignment target, and a target carries no type: measured for `Х = 1`,
/// `Х = Новый Структура` and `Результат = Запрос.Выполнить()`, the target is `Unknown` every
/// time, while the reads after it carry the type (for the last, `Union[QueryResult{Поле},
/// Undefined]`). Taking the first occurrence recorded `Unknown` for exactly the locals the map
/// exists to describe.
fn build_base_types_for_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    per_body_types: Option<&FxHashMap<hir_def::ExprId, TypeId>>,
) -> FxHashMap<Name, TypeId> {
    let unknown = db.unknown();
    let mut base_types: FxHashMap<Name, TypeId> = FxHashMap::default();
    let Some(per_body) = per_body_types else {
        return base_types;
    };
    for (expr_id, expr) in body.exprs_iter() {
        if let Expr::Path(name) = expr {
            let Some(tid) = per_body.get(&expr_id).copied() else {
                continue;
            };
            if tid != unknown {
                base_types.entry(fold_name(name)).or_insert(tid);
            }
        }
    }
    base_types
}

pub fn narrowed_type_at<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    result: &NarrowSolution,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
) -> Option<TypeId> {
    let cfg = result.cfg();
    let (node, stmt) = containing_vertex(body, cfg, expr_idx)?;
    let arms = result.state_at(node, stmt)?.get(name)?;
    // A CFG vertex spans the whole condition: its input still holds the value from
    // before an output write on the left of a short-circuit expression.
    if body.exprs_iter().any(|(_, expr)| {
        let Expr::BinaryOp { lhs, rhs, op: BinaryOp::And | BinaryOp::Or } = expr else {
            return false;
        };
        expr_covers_expr(body, *rhs, expr_idx)
            && expression_writes_property_output(body, *lhs, name)
    }) {
        return None;
    }
    Some(narrowed_arms_type(db, arms))
}

/// The type an arm set stands for; the empty set is the unknown type (see [`unknown_arms`]).
fn narrowed_arms_type<DB: TypeKernelDb + ?Sized>(db: &DB, arms: &[TypeId]) -> TypeId {
    if is_unknown_arms(arms) {
        db.unknown()
    } else {
        db.union(arms.to_vec())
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

/// Applies a guard from an enclosing `?(Усл, А, Б)` to an expression sitting in one of its arms.
///
/// Narrowing is a dataflow over the CFG, and the CFG does not branch inside an expression: both
/// arms live in the vertex that holds the condition, so the dataflow state is identical on either
/// side and a guard written in `Усл` never reaches them. The enclosing ternaries are therefore
/// walked lexically here.
///
/// Runs per call argument on hot bodies; the indexed form returns before any subtree walk when the
/// body spells no ternary, which is a cost guard. The kind of `base` is not one: a guard can fix
/// the type of a value that is not a union (`Флаг = Неопределено`).
pub fn refine_by_ternary_guard(
    db: &dyn TypeKernelDb,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
    base: TypeId,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    let mut refined = base;
    for (_, expr) in body.exprs_iter() {
        let Expr::Ternary { condition, then_expr, else_expr } = expr else {
            continue;
        };
        let on_true = if expr_covers_expr(body, *then_expr, expr_idx) {
            true
        } else if expr_covers_expr(body, *else_expr, expr_idx) {
            false
        } else {
            continue;
        };
        let Some(guard) = recognize_unshadowed_guard(*condition, body, guard_shadowed) else {
            continue;
        };
        if !guard_var(&guard).eq_ignore_case(name) {
            continue;
        }

        refined = refine_type_by_guard(db, &guard, on_true, name, refined);
    }
    refined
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

/// A lazy `И` / `ИЛИ`: left operand, right operand, and whether it is `И`.
type ShortCircuit = (ExprIdx, ExprIdx, bool);

/// Applies the guards the operands to the left prove for an expression sitting in the right
/// operand of a lazy `И` / `ИЛИ`.
///
/// 1C evaluates logical expressions lazily: `А И Б` reaches `Б` only when `А` is true, and
/// `А ИЛИ Б` only when `А` is false. Narrowing is a dataflow over the CFG, and the CFG does not
/// branch inside an expression, so the operands of one condition share a vertex and a guard
/// written in an earlier operand never reaches a later one. The enclosing operators are walked
/// lexically here, the way [`refine_by_ternary_guard`] walks the arms of a ternary.
///
/// What an operand proves is read off its own shape, not off the operator joining it to the
/// next one: `А И Б` proves both true when it is true and nothing when it is false, `А ИЛИ Б`
/// proves both false when it is false and nothing when it is true. `И` binds tighter than `ИЛИ`
/// in the tree the parser builds, so mixed chains need no precedence of their own.
pub fn refine_by_short_circuit_guard(
    db: &dyn TypeKernelDb,
    body: &Body,
    expr_idx: ExprIdx,
    name: &Name,
    base: TypeId,
    may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    let ops: Vec<ShortCircuit> = body
        .exprs_iter()
        .filter_map(|(_, expr)| match expr {
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::And } => Some((*lhs, *rhs, true)),
            Expr::BinaryOp { lhs, rhs, op: BinaryOp::Or } => Some((*lhs, *rhs, false)),
            _ => None,
        })
        .collect();
    refine_through_short_circuits(
        db,
        body,
        &ops,
        expr_idx,
        name,
        base,
        may_have_been_rebound,
        guard_shadowed,
    )
}

/// What the walk to a read meets, in the order the platform evaluates it.
enum LazyEvent {
    /// A guard the left operand of a lazy operator proves when the right one is reached.
    Fact(Guard, bool),
    /// A sub-expression evaluated before the read that may have rebound the name.
    Hazard(ExprIdx),
}

/// Applies the guarantees the earlier operands of the lazy `И` / `ИЛИ` enclosing `expr_idx`
/// give to the read, in one walk from the outermost such operator down to the read.
///
/// The walk emits two kinds of event in evaluation order: a fact for each guard on `name` the
/// left operand of an operator on the path proves, and a hazard for each call-bearing
/// sub-expression evaluated before the read. A fact survives when no hazard follows it, because
/// a write after the check describes the value from before it, while a write BEFORE the check
/// does not touch what the check established. That is why one ordered list answers what the
/// operand-granular question could not: a write inside the same compound operand, and a write
/// in an operand of the read's own expression.
///
/// Children are walked in the order the platform evaluates them. For a call that is the
/// receiver first, then the arguments, and it is measured rather than assumed: in a live 8.3.27
/// server context `ТЗ.Добавить().Установить(0, ТЗ.Количество())` stores 1, i.e. the row the
/// receiver call added already existed when the argument was evaluated, while taking the count
/// into a variable beforehand stores 0 in the same field, so the probe tells the two orders
/// apart. Every other construct is walked in child order, which is a best effort and not a
/// guarantee.
///
/// An operator whose left operand holds the read lends it nothing: that operand is evaluated
/// before the operator decides anything.
#[allow(
    clippy::too_many_arguments,
    reason = "the two predicates are the caller's answers; grouping would only rename them"
)]
fn refine_through_short_circuits(
    db: &dyn TypeKernelDb,
    body: &Body,
    ops: &[ShortCircuit],
    expr_idx: ExprIdx,
    name: &Name,
    base: TypeId,
    may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) -> TypeId {
    // The outermost operator is the one with the longest way down to the read.
    let mut outermost: Option<(&ShortCircuit, Vec<ExprIdx>)> = None;
    for op in ops {
        let mut path = Vec::new();
        if !(path_to(body, op.0, expr_idx, &mut path) || path_to(body, op.1, expr_idx, &mut path)) {
            continue;
        }
        if outermost.as_ref().is_none_or(|(_, longest)| path.len() > longest.len()) {
            outermost = Some((op, path));
        }
    }
    let Some(((lhs, rhs, is_and), path)) = outermost else {
        return base;
    };

    let mut events = Vec::new();
    walk_lazy_operands(body, (*lhs, *rhs, *is_and), &path, name, &mut events, guard_shadowed);

    let Some(first_fact) = events.iter().position(|event| matches!(event, LazyEvent::Fact(..)))
    else {
        return base;
    };
    // From the read backwards: a hazard kills every fact before it, so the first one that
    // answers yes ends the question.
    let mut surviving: Vec<(&Guard, bool)> = Vec::new();
    for (position, event) in events.iter().enumerate().rev() {
        match event {
            LazyEvent::Fact(guard, holds) => surviving.push((guard, *holds)),
            LazyEvent::Hazard(node) => {
                if position > first_fact && may_have_been_rebound(name, *node) {
                    break;
                }
            }
        }
    }

    let mut refined = base;
    for (guard, holds) in surviving.into_iter().rev() {
        refined = refine_type_by_guard(db, guard, holds, name, refined);
    }
    refined
}

/// The expressions from `root` down to `target`, both included; whether `root` covers it.
fn path_to(body: &Body, root: ExprIdx, target: ExprIdx, path: &mut Vec<ExprIdx>) -> bool {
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

fn push_hazard(body: &Body, node: ExprIdx, events: &mut Vec<LazyEvent>) {
    if holds_call(body, node) {
        events.push(LazyEvent::Hazard(node));
    }
}

/// The operands of one lazy operator on the way to the read; `path` starts at the operand that
/// holds it.
fn walk_lazy_operands(
    body: &Body,
    (lhs, rhs, is_and): ShortCircuit,
    path: &[ExprIdx],
    name: &Name,
    events: &mut Vec<LazyEvent>,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) {
    if path[0] == rhs {
        // The right operand is reached only past the left one, which proved its facts.
        operand_events(body, lhs, is_and, name, events, guard_shadowed);
    } else {
        debug_assert_eq!(path[0], lhs);
    }
    walk_to_read(body, path, name, events, guard_shadowed);
}

/// Events of the expressions evaluated before the read inside `path[0]`, which holds it.
fn walk_to_read(
    body: &Body,
    path: &[ExprIdx],
    name: &Name,
    events: &mut Vec<LazyEvent>,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) {
    let [expr, next, ..] = path else {
        return;
    };
    if let Expr::BinaryOp { lhs, rhs, op: op @ (BinaryOp::And | BinaryOp::Or) } =
        body.expr_idx(*expr)
    {
        walk_lazy_operands(
            body,
            (*lhs, *rhs, *op == BinaryOp::And),
            &path[1..],
            name,
            events,
            guard_shadowed,
        );
        return;
    }
    let mut children = Vec::new();
    for_each_expr_child(body, *expr, &mut |child| children.push(child));
    for child in children {
        if child == *next {
            walk_to_read(body, &path[1..], name, events, guard_shadowed);
            return;
        }
        push_hazard(body, child, events);
    }
}

/// What the operand `cond` proves when it evaluates to `truth`, with the hazards inside it, in
/// the order it is evaluated.
fn operand_events(
    body: &Body,
    cond: ExprIdx,
    truth: bool,
    name: &Name,
    events: &mut Vec<LazyEvent>,
    guard_shadowed: &mut dyn FnMut(&Name) -> bool,
) {
    if let Some(guard) = recognize_unshadowed_guard(cond, body, guard_shadowed) {
        if guard_var(&guard).eq_ignore_case(name) {
            events.push(LazyEvent::Fact(guard, truth));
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

/// The variable a guard talks about.
pub fn guard_var(guard: &Guard) -> &Name {
    match guard {
        Guard::TypeCheck { var, .. }
        | Guard::NotTypeCheck { var, .. }
        | Guard::IsUndefined { var }
        | Guard::IsNotUndefined { var }
        | Guard::ValueFilled { var } => var,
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
/// Statement-level narrowing is a dataflow ([`narrow_query`]) that inference cannot
/// consult, because that query is built on top of inference. What is wanted here is
/// purely syntactic anyway — a branch dominates its own statements — so the facts are
/// read off the `Если` tree directly, the way [`refine_by_ternary_guard`] reads the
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
    let push = |condition: ExprIdx, on_true: bool, acc: &mut Vec<BranchGuard>| {
        if let Some((guard, callees)) = recognize_guard_callees(condition, body) {
            acc.push(BranchGuard { guard, on_true, if_stmt: if_stmt_idx, callees });
        }
    };
    match branch {
        IfBranch::Then => push(if_stmt.condition, true, acc),
        IfBranch::ElsIf(index) => {
            push(if_stmt.condition, false, acc);
            for (earlier, (condition, _)) in if_stmt.elsif_branches.iter().enumerate() {
                push(*condition, earlier == index, acc);
                if earlier == index {
                    break;
                }
            }
        }
        IfBranch::Else => {
            push(if_stmt.condition, false, acc);
            for (condition, _) in if_stmt.elsif_branches.iter() {
                push(*condition, false, acc);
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

/// The statement lists directly nested in `stmt`.
fn nested_blocks(stmt: &Stmt) -> Vec<&[StmtIdx]> {
    match stmt {
        Stmt::If(if_stmt) => {
            let mut blocks: Vec<&[StmtIdx]> = vec![&if_stmt.then_branch];
            blocks.extend(if_stmt.elsif_branches.iter().map(|(_, branch)| &branch[..]));
            blocks.extend(if_stmt.else_branch.as_deref());
            blocks
        }
        Stmt::PreprocIf(pre) => {
            let mut blocks: Vec<&[StmtIdx]> = vec![&pre.then_branch];
            blocks.extend(pre.elsif_branches.iter().map(|(_, _, branch)| &branch[..]));
            blocks.extend(pre.else_branch.as_deref());
            blocks
        }
        Stmt::While { body: inner, .. }
        | Stmt::For { body: inner, .. }
        | Stmt::ForEach { body: inner, .. } => vec![inner],
        Stmt::Try { body: inner, except } => vec![inner, except],
        _ => Vec::new(),
    }
}

fn stmt_is_loop(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::While { .. } | Stmt::For { .. } | Stmt::ForEach { .. })
}

/// The statements of `stmts` and everything nested in them, in source order.
fn preorder(body: &Body, stmts: &[StmtIdx], out: &mut Vec<StmtIdx>) {
    for stmt in stmts {
        out.push(*stmt);
        for block in nested_blocks(body.stmt_idx(*stmt)) {
            preorder(body, block, out);
        }
    }
}

/// The branch of the `Если` `root` that holds `use_stmt`: sibling branches are never entered
/// together with it.
fn branch_holding(body: &Body, root: StmtIdx, use_stmt: StmtIdx) -> Option<&[StmtIdx]> {
    let Stmt::If(if_stmt) = body.stmt_idx(root) else {
        return None;
    };
    let mut branches: Vec<&[StmtIdx]> = vec![&if_stmt.then_branch];
    branches.extend(if_stmt.elsif_branches.iter().map(|(_, branch)| &branch[..]));
    branches.extend(if_stmt.else_branch.as_deref());
    branches.into_iter().find(|stmts| stmts.iter().any(|s| stmt_covers_stmt(body, *s, use_stmt)))
}

/// Whether a write made at `target` can reach the read in `use_stmt` without the condition of
/// the `Если` `root` being evaluated again, so that the fact it established no longer holds
/// for the value read.
///
/// Inside the branch that holds the read, that is a write before the read (an enclosing
/// statement's own header counts, it runs first), or a write sharing with the read a loop that
/// is itself inside the branch: the back edge brings it round without passing the condition.
/// A write after the read whose only way back is a loop enclosing the whole `Если` does not
/// qualify - the condition is tested again on the way. The `Если` itself (a write made while
/// its condition is evaluated) answers `true`: it may follow the test. A write in a sibling
/// branch cannot reach the read except through a loop around the `Если`, so it answers `false`.
pub fn write_reaches_read_untested(
    body: &Body,
    root: StmtIdx,
    use_stmt: StmtIdx,
    target: StmtIdx,
) -> bool {
    if target == root {
        return true;
    }
    let Some(branch) = branch_holding(body, root, use_stmt) else {
        return false;
    };
    if !branch.iter().any(|s| stmt_covers_stmt(body, *s, target)) {
        return false;
    }
    let mut order = Vec::new();
    preorder(body, branch, &mut order);
    let position = |stmt: StmtIdx| order.iter().position(|s| *s == stmt);
    let (Some(read_at), Some(write_at)) = (position(use_stmt), position(target)) else {
        return true;
    };
    if write_at <= read_at {
        return true;
    }
    order.iter().any(|candidate| {
        stmt_is_loop(body.stmt_idx(*candidate))
            && stmt_covers_stmt(body, *candidate, use_stmt)
            && stmt_covers_stmt(body, *candidate, target)
    })
}

/// Whether the branch of the `Если` `root` that holds `use_stmt` rebinds `name` in a way
/// reaching definitions cannot attribute to a statement: a `Для` / `Для Каждого` whose loop
/// variable is `name` (its definition carries a binding, not a statement) and which reaches
/// the read without the condition being tested again (see [`write_reaches_read_untested`]):
/// one enclosing the read, or standing before it. A loop standing after the read does not
/// count. Sibling branches are never entered together with this one, so they are not walked.
///
/// A label needs no check here: `push_branch_guards` already gives a branch holding one no
/// guard at all, so a jump back into the branch never reaches a narrowed receiver.
pub fn loop_variable_rebinds_within(
    body: &Body,
    root: StmtIdx,
    use_stmt: StmtIdx,
    name: &Name,
) -> bool {
    let Some(branch) = branch_holding(body, root, use_stmt) else {
        return false;
    };
    let mut order = Vec::new();
    preorder(body, branch, &mut order);
    order.into_iter().any(|stmt| match body.stmt_idx(stmt) {
        Stmt::For { var, .. } | Stmt::ForEach { var, .. } => {
            body.binding_idx(*var).name.eq_ignore_case(name)
                && write_reaches_read_untested(body, root, use_stmt, stmt)
        }
        _ => false,
    })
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
    narrowed_type_at(db, &result, body, expr_id.to_idx(), name).unwrap_or(base)
}

/// [`narrow_or_base`] for callers that hold the body's dataflow result and
/// its [`NarrowExprIndex`], paying the vertex lookup instead of a CFG scan.
pub fn narrow_or_base_indexed<DB: HirDatabase + ?Sized>(
    db: &DB,
    body: &Body,
    result: &NarrowSolution,
    index: &NarrowExprIndex,
    expr_id: ExprId,
    base: TypeId,
) -> TypeId {
    let Expr::Path(name) = body.expr(expr_id) else {
        return base;
    };
    let narrowed = || -> Option<TypeId> {
        let (node, stmt) = index.site_of(expr_id.to_idx())?;
        let arms = result.state_at(node, stmt)?.get(name)?;
        Some(narrowed_arms_type(db, arms))
    };
    narrowed().unwrap_or(base)
}

/// The vertex whose roots cover the expression, and the statement of that vertex holding it
/// when the vertex is a basic block.
fn containing_vertex(
    body: &Body,
    cfg: &cfg::ControlFlowGraph,
    expr_idx: ExprIdx,
) -> Option<(cfg::NodeIndex, Option<StmtIdx>)> {
    use cfg::CfgVertex;

    for (node_idx, vertex) in cfg.vertices() {
        let mut stmt = None;
        let covers = match vertex {
            CfgVertex::BasicBlock(bb) => {
                stmt = bb
                    .statements()
                    .iter()
                    .map(|stmt_id| stmt_id.to_idx())
                    .find(|stmt_idx| stmt_covers_expr(body, *stmt_idx, expr_idx));
                stmt.is_some()
            }
            CfgVertex::Conditional(v) => expr_covers_expr(body, v.condition.to_idx(), expr_idx),
            CfgVertex::WhileHeader(v) => expr_covers_expr(body, v.condition.to_idx(), expr_idx),
            CfgVertex::LoopEntry(v) => {
                v.roots().iter().any(|root| expr_covers_expr(body, root.to_idx(), expr_idx))
            }
            CfgVertex::ForHeader(_)
            | CfgVertex::ForEachHeader(_)
            | CfgVertex::Try
            | CfgVertex::PreprocCondition(_)
            | CfgVertex::Exit => false,
        };
        if covers {
            return Some((node_idx, stmt));
        }
    }
    None
}

fn stmt_covers_expr(body: &Body, stmt_idx: StmtIdx, target: ExprIdx) -> bool {
    let mut found = false;
    for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
        if !found {
            found = expr_covers_expr(body, root, target);
        }
    });
    found
}

pub(crate) fn expr_covers_expr(body: &Body, root: ExprIdx, target: ExprIdx) -> bool {
    if root == target {
        return true;
    }
    let mut found = false;
    for_each_expr_child(body, root, &mut |child| {
        if !found {
            found = expr_covers_expr(body, child, target);
        }
    });
    found
}

/// A vertex and, in a basic block, the statement holding the expression.
type VertexSite = (cfg::NodeIndex, Option<StmtIdx>);

/// Inverted [`containing_vertex`]: every expression of a body mapped to its
/// CFG vertex in one pass. `containing_vertex` walks all vertices per lookup,
/// which is fine for a one-off query but quadratic when a caller resolves
/// narrowed types for every path expression of a body (semantic
/// highlighting).
pub struct NarrowExprIndex {
    expr_to_vertex: FxHashMap<ExprIdx, VertexSite>,
    short_circuit_ops: Vec<ShortCircuit>,
    ternaries: Vec<(ExprIdx, ExprIdx, ExprIdx)>,
}

impl NarrowExprIndex {
    /// First vertex in `cfg.vertices()` order whose roots cover the
    /// expression — the same winner `containing_vertex` picks.
    pub fn build(body: &Body, cfg: &cfg::ControlFlowGraph) -> Self {
        use cfg::CfgVertex;

        let mut expr_to_vertex = FxHashMap::default();
        for (node_idx, vertex) in cfg.vertices() {
            let mut add_tree = |root: ExprIdx| {
                collect_expr_tree(body, root, (node_idx, None), &mut expr_to_vertex);
            };
            match vertex {
                CfgVertex::BasicBlock(bb) => {
                    for stmt_id in bb.statements() {
                        let stmt_idx = stmt_id.to_idx();
                        for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
                            collect_expr_tree(
                                body,
                                root,
                                (node_idx, Some(stmt_idx)),
                                &mut expr_to_vertex,
                            );
                        });
                    }
                }
                CfgVertex::Conditional(v) => add_tree(v.condition.to_idx()),
                CfgVertex::WhileHeader(v) => add_tree(v.condition.to_idx()),
                CfgVertex::LoopEntry(v) => {
                    for root in v.roots() {
                        add_tree(root.to_idx());
                    }
                }
                CfgVertex::ForHeader(_)
                | CfgVertex::ForEachHeader(_)
                | CfgVertex::Try
                | CfgVertex::PreprocCondition(_)
                | CfgVertex::Exit => {}
            }
        }
        let mut short_circuit_ops = Vec::new();
        let mut ternaries = Vec::new();
        for (_, expr) in body.exprs_iter() {
            match expr {
                Expr::BinaryOp { lhs, rhs, op: op @ (BinaryOp::And | BinaryOp::Or) } => {
                    short_circuit_ops.push((*lhs, *rhs, *op == BinaryOp::And));
                }
                Expr::Ternary { condition, then_expr, else_expr } => {
                    ternaries.push((*condition, *then_expr, *else_expr));
                }
                _ => {}
            }
        }
        Self { expr_to_vertex, short_circuit_ops, ternaries }
    }

    pub fn vertex_of(&self, expr: ExprIdx) -> Option<cfg::NodeIndex> {
        self.expr_to_vertex.get(&expr).map(|(node, _)| *node)
    }

    fn site_of(&self, expr: ExprIdx) -> Option<VertexSite> {
        self.expr_to_vertex.get(&expr).copied()
    }

    /// Indexed equivalent of [`narrowed_type_at`] without per-lookup scans of the
    /// whole CFG or expression arena.
    pub fn narrowed_type_at<DB: TypeKernelDb + ?Sized>(
        &self,
        db: &DB,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
    ) -> Option<TypeId> {
        let (node, stmt) = self.site_of(expr_idx)?;
        let arms = result.state_at(node, stmt)?.get(name)?;
        if self.short_circuit_ops.iter().any(|(lhs, rhs, _)| {
            expr_covers_expr(body, *rhs, expr_idx)
                && expression_writes_property_output(body, *lhs, name)
        }) {
            return None;
        }
        Some(narrowed_arms_type(db, arms))
    }

    /// Indexed equivalent of [`refine_by_short_circuit_guard`].
    #[allow(
        clippy::too_many_arguments,
        reason = "the two predicates are the caller's answers; grouping would only rename them"
    )]
    pub fn refine_by_short_circuit_guard(
        &self,
        db: &dyn TypeKernelDb,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        base: TypeId,
        may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
        guard_shadowed: &mut dyn FnMut(&Name) -> bool,
    ) -> TypeId {
        if self.short_circuit_ops.is_empty() {
            return base;
        }
        refine_through_short_circuits(
            db,
            body,
            &self.short_circuit_ops,
            expr_idx,
            name,
            base,
            may_have_been_rebound,
            guard_shadowed,
        )
    }

    /// Indexed equivalent of [`refine_by_ternary_guard`].
    pub fn refine_by_ternary_guard(
        &self,
        db: &dyn TypeKernelDb,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        base: TypeId,
        guard_shadowed: &mut dyn FnMut(&Name) -> bool,
    ) -> TypeId {
        if self.ternaries.is_empty() {
            return base;
        }
        let mut refined = base;
        for &(condition, then_expr, else_expr) in &self.ternaries {
            let on_true = if expr_covers_expr(body, then_expr, expr_idx) {
                true
            } else if expr_covers_expr(body, else_expr, expr_idx) {
                false
            } else {
                continue;
            };
            let Some(guard) = recognize_unshadowed_guard(condition, body, guard_shadowed) else {
                continue;
            };
            if !guard_var(&guard).eq_ignore_case(name) {
                continue;
            }
            refined = refine_type_by_guard(db, &guard, on_true, name, refined);
        }
        refined
    }
}

fn collect_expr_tree(
    body: &Body,
    root: ExprIdx,
    node: VertexSite,
    out: &mut FxHashMap<ExprIdx, VertexSite>,
) {
    out.entry(root).or_insert(node);
    for_each_expr_child(body, root, &mut |child| collect_expr_tree(body, child, node, out));
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_types::testing::InMemoryDb;
    use hir_def::hir::UnaryOp;

    /// Narrowing over the graph built from `body` itself.
    fn narrow_own_graph(
        db: &dyn TypeKernelDb,
        body: Body,
        base_types: FxHashMap<Name, TypeId>,
    ) -> Option<NarrowSolution> {
        let cfg =
            Arc::new(cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), &body));
        narrow_body(db, &body, cfg, base_types)
    }

    fn kdb() -> InMemoryDb {
        InMemoryDb::new()
    }

    fn arm_set(db: &dyn TypeKernelDb, ids: Vec<TypeId>) -> Box<[TypeId]> {
        normalize_arms(db, ids)
    }

    fn overlay_type_id(db: &dyn TypeKernelDb, s: &NarrowState, name: &str) -> Option<TypeId> {
        let arms = s.get(&Name::new(name))?;
        Some(db.union(arms.to_vec()))
    }

    fn type_id_of_arms(db: &dyn TypeKernelDb, arms: &[TypeId]) -> TypeId {
        if arms.is_empty() {
            return db.unknown();
        }
        db.union(arms.to_vec())
    }

    struct ExprBuilder {
        body: Body,
    }

    impl ExprBuilder {
        fn new() -> Self {
            Self { body: Body::new() }
        }

        fn alloc(&mut self, expr: Expr) -> ExprIdx {
            self.body.exprs_mut().alloc(expr)
        }

        fn path(&mut self, name: &str) -> ExprIdx {
            self.alloc(Expr::Path(Name::new(name)))
        }

        fn string_lit(&mut self, s: &str) -> ExprIdx {
            self.alloc(Expr::Literal(Literal::String(s.to_string())))
        }

        fn undefined(&mut self) -> ExprIdx {
            self.alloc(Expr::Literal(Literal::Undefined))
        }

        fn call(&mut self, callee: ExprIdx, args: Vec<ExprIdx>) -> ExprIdx {
            self.alloc(Expr::Call { callee, args: args.into_boxed_slice() })
        }

        fn bin(&mut self, lhs: ExprIdx, rhs: ExprIdx, op: BinaryOp) -> ExprIdx {
            self.alloc(Expr::BinaryOp { lhs, rhs, op })
        }

        fn assign(&mut self, target: ExprIdx, value: ExprIdx) -> StmtIdx {
            self.body.stmts_mut().alloc(Stmt::Assign { target, value })
        }

        fn if_then(&mut self, condition: ExprIdx, then_stmt: StmtIdx) -> StmtIdx {
            let if_stmt = hir_def::hir::IfStmt {
                condition,
                then_branch: Box::from([then_stmt]),
                elsif_branches: Box::from([]),
                else_branch: None,
            };
            self.body.stmts_mut().alloc(Stmt::If(Box::new(if_stmt)))
        }

        fn if_then_else(
            &mut self,
            condition: ExprIdx,
            then_stmt: StmtIdx,
            else_stmt: StmtIdx,
        ) -> StmtIdx {
            let if_stmt = hir_def::hir::IfStmt {
                condition,
                then_branch: Box::from([then_stmt]),
                elsif_branches: Box::from([]),
                else_branch: Some(Box::from([else_stmt])),
            };
            self.body.stmts_mut().alloc(Stmt::If(Box::new(if_stmt)))
        }

        fn if_then_elsif(
            &mut self,
            condition: ExprIdx,
            then_stmt: StmtIdx,
            elsif_cond: ExprIdx,
            elsif_stmt: StmtIdx,
        ) -> StmtIdx {
            let if_stmt = hir_def::hir::IfStmt {
                condition,
                then_branch: Box::from([then_stmt]),
                elsif_branches: Box::from([(elsif_cond, Box::from([elsif_stmt]))]),
                else_branch: None,
            };
            self.body.stmts_mut().alloc(Stmt::If(Box::new(if_stmt)))
        }

        fn while_stmt(&mut self, condition: ExprIdx, body_stmt: StmtIdx) -> StmtIdx {
            self.body.stmts_mut().alloc(Stmt::While { condition, body: Box::from([body_stmt]) })
        }

        fn set_top_level(&mut self, stmts: Vec<StmtIdx>) {
            self.body.set_body_stmts(stmts.into_boxed_slice());
        }
    }

    #[test]
    fn recognizes_type_check_direct() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let typznc_callee = b.path("ТипЗнч");
        let lhs = b.call(typznc_callee, vec![x]);
        let tip_callee = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip_callee, vec![s]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() })
        );
    }

    #[test]
    fn recognizes_type_check_reversed() {
        let mut b = ExprBuilder::new();
        let tip_callee = b.path("Тип");
        let s = b.string_lit("Массив");
        let lhs = b.call(tip_callee, vec![s]);
        let x = b.path("Данные");
        let typznc_callee = b.path("ТипЗнч");
        let rhs = b.call(typznc_callee, vec![x]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::TypeCheck {
                var: Name::new("Данные"), type_name: "Массив".to_string()
            })
        );
    }

    #[test]
    fn recognizes_type_check_english_spelling() {
        let mut b = ExprBuilder::new();
        let x = b.path("X");
        let typeof_callee = b.path("TypeOf");
        let lhs = b.call(typeof_callee, vec![x]);
        let type_callee = b.path("Type");
        let s = b.string_lit("String");
        let rhs = b.call(type_callee, vec![s]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::TypeCheck { var: Name::new("X"), type_name: "String".to_string() })
        );
    }

    #[test]
    fn recognizes_type_check_case_insensitive() {
        let mut b = ExprBuilder::new();
        let x = b.path("а");
        let typznc_callee = b.path("тИпЗнЧ");
        let lhs = b.call(typznc_callee, vec![x]);
        let tip_callee = b.path("ТИП");
        let s = b.string_lit("Число");
        let rhs = b.call(tip_callee, vec![s]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert!(matches!(recognize_guard(guard, &b.body), Some(Guard::TypeCheck { .. })));
    }

    #[test]
    fn recognizes_is_undefined() {
        let mut b = ExprBuilder::new();
        let lhs = b.path("Х");
        let rhs = b.undefined();
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::IsUndefined { var: Name::new("Х") })
        );
    }

    #[test]
    fn recognizes_is_undefined_reversed() {
        let mut b = ExprBuilder::new();
        let lhs = b.undefined();
        let rhs = b.path("Х");
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::IsUndefined { var: Name::new("Х") })
        );
    }

    #[test]
    fn recognizes_is_not_undefined() {
        let mut b = ExprBuilder::new();
        let lhs = b.path("Х");
        let rhs = b.undefined();
        let guard = b.bin(lhs, rhs, BinaryOp::Neq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::IsNotUndefined { var: Name::new("Х") })
        );
    }

    #[test]
    fn recognizes_is_not_undefined_reversed() {
        let mut b = ExprBuilder::new();
        let lhs = b.undefined();
        let rhs = b.path("Х");
        let guard = b.bin(lhs, rhs, BinaryOp::Neq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::IsNotUndefined { var: Name::new("Х") })
        );
    }

    #[test]
    fn recognizes_value_filled() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let callee = b.path("ЗначениеЗаполнено");
        let call = b.call(callee, vec![x]);

        assert_eq!(
            recognize_guard(call, &b.body),
            Some(Guard::ValueFilled { var: Name::new("Х") })
        );
    }

    #[test]
    fn recognizes_value_filled_english() {
        let mut b = ExprBuilder::new();
        let x = b.path("X");
        let callee = b.path("ValueIsFilled");
        let call = b.call(callee, vec![x]);

        assert_eq!(
            recognize_guard(call, &b.body),
            Some(Guard::ValueFilled { var: Name::new("X") })
        );
    }

    #[test]
    fn does_not_recognize_random_binary_op() {
        let mut b = ExprBuilder::new();
        let lhs = b.path("Х");
        let rhs = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let expr = b.bin(lhs, rhs, BinaryOp::Add);

        assert_eq!(recognize_guard(expr, &b.body), None);
    }

    #[test]
    fn recognizes_negated_type_check_as_its_own_guard() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let typznc_callee = b.path("ТипЗнч");
        let lhs = b.call(typznc_callee, vec![x]);
        let tip_callee = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip_callee, vec![s]);
        let guard = b.bin(lhs, rhs, BinaryOp::Neq);

        assert_eq!(
            recognize_guard(guard, &b.body),
            Some(Guard::NotTypeCheck {
                var: Name::new("Х"), type_name: "Строка".to_string()
            })
        );
    }

    #[test]
    fn does_not_recognize_unary_not() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let callee = b.path("ЗначениеЗаполнено");
        let call = b.call(callee, vec![x]);
        let negated = b.alloc(Expr::UnaryOp { expr: call, op: UnaryOp::Not });

        assert_eq!(recognize_guard(negated, &b.body), None);
    }

    #[test]
    fn does_not_recognize_or_composition() {
        let mut b = ExprBuilder::new();

        let build_tc = |b: &mut ExprBuilder, type_lit: &str| {
            let x = b.path("Х");
            let tz = b.path("ТипЗнч");
            let lhs = b.call(tz, vec![x]);
            let tp = b.path("Тип");
            let s = b.string_lit(type_lit);
            let rhs = b.call(tp, vec![s]);
            b.bin(lhs, rhs, BinaryOp::Eq)
        };

        let left = build_tc(&mut b, "Строка");
        let right = build_tc(&mut b, "Число");
        let or_expr = b.bin(left, right, BinaryOp::Or);

        assert_eq!(recognize_guard(or_expr, &b.body), None);
    }

    #[test]
    fn does_not_recognize_type_check_with_non_string_arg() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let tz = b.path("ТипЗнч");
        let lhs = b.call(tz, vec![x]);
        let tp = b.path("Тип");
        let dynamic_arg = b.path("СомеПеременная");
        let rhs = b.call(tp, vec![dynamic_arg]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_multi_arg_type_of() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let y = b.path("Y");
        let tz = b.path("ТипЗнч");
        let lhs = b.call(tz, vec![x, y]);
        let tp = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tp, vec![s]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_value_filled_with_no_args() {
        let mut b = ExprBuilder::new();
        let callee = b.path("ЗначениеЗаполнено");
        let call = b.call(callee, vec![]);

        assert_eq!(recognize_guard(call, &b.body), None);
    }

    #[test]
    fn does_not_recognize_value_filled_with_literal_arg() {
        let mut b = ExprBuilder::new();
        let lit = b.string_lit("hi");
        let callee = b.path("ЗначениеЗаполнено");
        let call = b.call(callee, vec![lit]);

        assert_eq!(recognize_guard(call, &b.body), None);
    }

    #[test]
    fn does_not_recognize_field_receiver() {
        let mut b = ExprBuilder::new();
        let obj = b.path("Объект");
        let field = b.alloc(Expr::Field { base: obj, field: Name::new("Поле") });
        let rhs = b.undefined();
        let guard = b.bin(field, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_missing_literal() {
        let mut b = ExprBuilder::new();
        let lhs = b.path("Х");
        let rhs = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_path_eq_path() {
        let mut b = ExprBuilder::new();
        let lhs = b.path("Х");
        let rhs = b.path("Y");
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_type_check_on_type_check() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let tz1 = b.path("ТипЗнч");
        let lhs = b.call(tz1, vec![x]);
        let y = b.path("Y");
        let tz2 = b.path("ТипЗнч");
        let rhs = b.call(tz2, vec![y]);
        let guard = b.bin(lhs, rhs, BinaryOp::Eq);

        assert_eq!(recognize_guard(guard, &b.body), None);
    }

    #[test]
    fn does_not_recognize_ternary() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let und = b.undefined();
        let condition = b.bin(x, und, BinaryOp::Eq);
        let then_expr = b.path("А");
        let else_expr = b.path("Б");
        let ternary = b.alloc(Expr::Ternary { condition, then_expr, else_expr });

        assert_eq!(recognize_guard(ternary, &b.body), None);
    }

    #[test]
    fn does_not_recognize_value_filled_on_field() {
        let mut b = ExprBuilder::new();
        let obj = b.path("Объект");
        let field = b.alloc(Expr::Field { base: obj, field: Name::new("Поле") });
        let callee = b.path("ЗначениеЗаполнено");
        let call = b.call(callee, vec![field]);

        assert_eq!(recognize_guard(call, &b.body), None);
    }

    fn state_with(db: &dyn TypeKernelDb, entries: &[(&str, TypeId)]) -> NarrowState {
        let mut s = NarrowState::new();
        for (n, id) in entries {
            let arms = arm_set(db, vec![*id]);
            if !arms.is_empty() {
                s.narrowed.insert(fold_name(&Name::new(n)), arms);
            }
        }
        s
    }

    #[test]
    fn lattice_join_empty_with_empty_is_empty() {
        let a = NarrowState::new();
        let b = NarrowState::new();
        assert!(a.join(&b).is_empty());
    }

    #[test]
    fn lattice_join_drops_one_sided_entry() {
        let db = kdb();
        let a = state_with(&db, &[("Х", db.string(None, false))]);
        let b = NarrowState::new();
        let joined = a.join(&b);
        assert_eq!(joined.get(&Name::new("Х")), None);

        let joined_rev = b.join(&a);
        assert_eq!(joined_rev.get(&Name::new("Х")), None);
    }

    #[test]
    fn lattice_join_equal_entries_stay_equal() {
        let db = kdb();
        let a = state_with(&db, &[("Х", db.string(None, false))]);
        let b = state_with(&db, &[("Х", db.string(None, false))]);
        let joined = a.join(&b);
        assert_eq!(overlay_type_id(&db, &joined, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn lattice_join_different_entries_go_to_union() {
        let db = kdb();
        let a = state_with(&db, &[("Х", db.string(None, false))]);
        let b = state_with(&db, &[("Х", db.number(None, None))]);
        let joined = a.join(&b);
        let expected = db.union(vec![db.string(None, false), db.number(None, None)]);
        assert_eq!(overlay_type_id(&db, &joined, "Х"), Some(expected));
    }

    #[test]
    fn lattice_join_clears_pending_guard() {
        let mut a = NarrowState::new();
        a.pending_guard = Some(Guard::IsUndefined { var: Name::new("Х") });
        let b = NarrowState::new();
        assert!(a.join(&b).pending_guard.is_none());
        assert!(b.join(&a).pending_guard.is_none());
    }

    fn transfer_no_bases(db: &dyn TypeKernelDb) -> NarrowingTransfer<'_> {
        NarrowingTransfer::new(db, FxHashMap::default())
    }

    fn transfer_with_bases<'a>(
        db: &'a dyn TypeKernelDb,
        entries: &[(&str, TypeId)],
    ) -> NarrowingTransfer<'a> {
        let mut bases = FxHashMap::default();
        for (name, id) in entries {
            bases.insert(fold_name(&Name::new(name)), *id);
        }
        NarrowingTransfer::new(db, bases)
    }

    #[test]
    fn apply_guard_type_check_true_maps_to_named_ty() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            true,
        );
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_type_check_true_promotes_array_to_typed_array_base() {
        let db = kdb();
        let tr = transfer_with_bases(&db, &[("М", db.array(Some(db.string(None, false))))]);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            true,
        );
        assert_eq!(overlay_type_id(&db, &s, "М"), Some(db.array(Some(db.string(None, false)))));
    }

    #[test]
    fn apply_guard_type_check_true_promotes_array_through_union_base() {
        let db = kdb();
        let typed = db.array(Some(db.number(None, None)));
        let tr = transfer_with_bases(&db, &[("М", db.union(vec![typed, db.undefined()]))]);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            true,
        );
        assert_eq!(overlay_type_id(&db, &s, "М"), Some(typed));
    }

    #[test]
    fn apply_guard_type_check_true_preserves_both_array_and_typed_array_arms() {
        let db = kdb();
        let typed = db.array(Some(db.string(None, false)));
        let tr = transfer_with_bases(
            &db,
            &[("М", db.union(vec![typed, db.array(None), db.number(None, None)]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            true,
        );
        let expected = db.union(vec![typed, db.array(None)]);
        assert_eq!(overlay_type_id(&db, &s, "М"), Some(expected));
    }

    #[test]
    fn apply_guard_type_check_false_removes_typed_array_arm() {
        let db = kdb();
        let typed = db.array(Some(db.string(None, false)));
        let tr = transfer_with_bases(&db, &[("М", db.union(vec![typed, db.number(None, None)]))]);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            false,
        );
        assert_eq!(overlay_type_id(&db, &s, "М"), Some(db.number(None, None)));
    }

    #[test]
    fn apply_guard_type_check_false_drops_typed_array_only_base_to_dead() {
        let db = kdb();
        let typed = db.array(Some(db.string(None, false)));
        let tr = transfer_with_bases(&db, &[("М", typed)]);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            false,
        );
        assert_eq!(s.get(&Name::new("М")), None);
    }

    #[test]
    fn apply_guard_type_check_true_keeps_array_when_base_has_no_typed_array() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("М", db.union(vec![db.number(None, None), db.string(None, false)]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("М"), type_name: "Массив".to_string() },
            true,
        );
        assert_eq!(overlay_type_id(&db, &s, "М"), Some(db.array(None)));
    }

    #[test]
    fn apply_guard_type_check_false_without_base_is_overlay_noop() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            false,
        );
        assert_eq!(s.get(&Name::new("Х")), None);
    }

    #[test]
    fn apply_guard_type_check_false_narrows_binary_union_to_singleton() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Х", db.union(vec![db.number(None, None), db.string(None, false)]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            false,
        );
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.number(None, None)));
    }

    #[test]
    fn apply_guard_type_check_false_narrows_ternary_union_to_union() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[(
                "Х",
                db.union(vec![
                    db.number(None, None),
                    db.string(None, false),
                    db.date(DateComponent::DateTime),
                ]),
            )],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            false,
        );
        let expected = db.union(vec![db.number(None, None), db.date(DateComponent::DateTime)]);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(expected));
    }

    #[test]
    fn apply_guard_type_check_false_on_exhausted_union_is_overlay_noop() {
        let db = kdb();
        let tr = transfer_with_bases(&db, &[("Х", db.string(None, false))]);
        let mut s = NarrowState::new();
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            false,
        );
        assert_eq!(s.get(&Name::new("Х")), None);
    }

    #[test]
    fn apply_guard_imprecise_refinement_preserves_prior_narrowing() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut s = state_with(&db, &[("Х", db.string(None, false))]);
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Число".to_string() },
            false,
        );
        assert_eq!(
            overlay_type_id(&db, &s, "Х"),
            Some(db.string(None, false)),
            "imprecise refinement must leave prior narrowing intact"
        );
    }

    const UNRESOLVABLE: &str = "НесуществующийТипДляПроверки";

    #[test]
    fn checked_type_by_name_separates_types_from_gaps() {
        let db = kdb();
        assert_eq!(checked_type_by_name(&db, "Число"), Some(db.number(None, None)));
        assert_eq!(checked_type_by_name(&db, " Строка "), Some(db.string(None, false)));
        assert_eq!(checked_type_by_name(&db, UNRESOLVABLE), None);
        assert_eq!(checked_type_by_name(&db, ""), None);
        // A bare metadata-kind spelling names "any value of this kind", not one type.
        assert_eq!(checked_type_by_name(&db, "СправочникСсылка"), None);
        let object = checked_type_by_name(&db, "СправочникОбъект.Справочник1");
        assert!(object.is_some_and(|id| id != db.unknown()), "a qualified name resolves");
    }

    #[test]
    fn apply_guard_type_check_true_on_unresolvable_name_drops_the_prior_type() {
        let db = kdb();
        let tr = transfer_with_bases(&db, &[("Х", db.string(None, false))]);
        let mut s = state_with(&db, &[("Х", db.string(None, false))]);
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: UNRESOLVABLE.to_string() },
            true,
        );
        assert_eq!(s.get(&Name::new("Х")), Some(&[][..]), "tracked, with no known type");
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.unknown()));
    }

    #[test]
    fn apply_guard_type_check_false_on_unresolvable_name_keeps_the_prior_type() {
        let db = kdb();
        let tr = transfer_with_bases(&db, &[("Х", db.string(None, false))]);
        let mut s = state_with(&db, &[("Х", db.string(None, false))]);
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: UNRESOLVABLE.to_string() },
            false,
        );
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_type_check_false_after_unknown_stays_unknown() {
        let db = kdb();
        let tr = transfer_with_bases(&db, &[("Х", db.string(None, false))]);
        let mut s = NarrowState::new();
        s.narrowed.insert(fold_name(&Name::new("Х")), unknown_arms());
        tr.apply_guard(
            &mut s,
            &Guard::TypeCheck { var: Name::new("Х"), type_name: "Строка".to_string() },
            false,
        );
        assert_eq!(s.get(&Name::new("Х")), Some(&[][..]));
    }

    #[test]
    fn lattice_join_with_an_unknown_path_is_unknown() {
        let db = kdb();
        let known = state_with(&db, &[("Х", db.string(None, false))]);
        let mut unknown = NarrowState::new();
        unknown.narrowed.insert(fold_name(&Name::new("Х")), unknown_arms());
        assert_eq!(known.join(&unknown).get(&Name::new("Х")), Some(&[][..]));
        assert_eq!(unknown.join(&known).get(&Name::new("Х")), Some(&[][..]));
    }

    #[test]
    fn apply_guard_not_type_check_is_the_type_check_with_the_branches_swapped() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let tr = transfer_with_bases(&db, &[("Х", base)]);
        let guard =
            Guard::NotTypeCheck { var: Name::new("Х"), type_name: "Число".to_string() };

        let mut when_false = NarrowState::new();
        tr.apply_guard(&mut when_false, &guard, false);
        assert_eq!(overlay_type_id(&db, &when_false, "Х"), Some(db.number(None, None)));

        let mut when_true = NarrowState::new();
        tr.apply_guard(&mut when_true, &guard, true);
        assert_eq!(overlay_type_id(&db, &when_true, "Х"), Some(db.string(None, false)));
    }

    /// `ТипЗнч(Х) = Тип("Т")` / `<>` over the variable `Х`.
    fn type_check(b: &mut ExprBuilder, var: &str, type_name: &str, op: BinaryOp) -> ExprIdx {
        let x = b.path(var);
        let type_of = b.path("ТипЗнч");
        let lhs = b.call(type_of, vec![x]);
        let ctor = b.path("Тип");
        let literal = b.string_lit(type_name);
        let rhs = b.call(ctor, vec![literal]);
        b.bin(lhs, rhs, op)
    }

    /// `Ф(Х)`: the use the lazy operators are asked about.
    fn use_of(b: &mut ExprBuilder, var: &str) -> (ExprIdx, ExprIdx) {
        let x = b.path(var);
        let callee = b.path("Ф");
        (b.call(callee, vec![x]), x)
    }

    fn number_or_undefined(db: &dyn TypeKernelDb) -> TypeId {
        db.union(vec![db.number(None, None), db.undefined()])
    }

    fn refined_use(db: &dyn TypeKernelDb, b: &ExprBuilder, x: ExprIdx, base: TypeId) -> TypeId {
        refine_by_short_circuit_guard(
            db,
            &b.body,
            x,
            &Name::new("Х"),
            base,
            &mut |_, _| false,
            &mut |_| false,
        )
    }

    #[test]
    fn or_right_operand_sees_the_left_operand_false() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Neq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(check, call, BinaryOp::Or);
        let base = number_or_undefined(&db);
        assert_eq!(refined_use(&db, &b, x, base), db.number(None, None));
    }

    #[test]
    fn and_right_operand_sees_the_left_operand_true() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Eq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(check, call, BinaryOp::And);
        let base = number_or_undefined(&db);
        assert_eq!(refined_use(&db, &b, x, base), db.number(None, None));
    }

    #[test]
    fn a_chain_composes_every_operand_to_the_left() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        // Х = Неопределено ИЛИ ТипЗнч(Х) <> Тип("Строка") ИЛИ Ф(Х): the third operand is reached
        // only when both operands failed, so the value is not undefined and IS a string.
        let x0 = b.path("Х");
        let undefined = b.undefined();
        let is_undefined = b.bin(x0, undefined, BinaryOp::Eq);
        let not_string = type_check(&mut b, "Х", "Строка", BinaryOp::Neq);
        let head = b.bin(is_undefined, not_string, BinaryOp::Or);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(head, call, BinaryOp::Or);
        let base = db.union(vec![db.number(None, None), db.string(None, false), db.undefined()]);
        assert_eq!(refined_use(&db, &b, x, base), db.string(None, false));
    }

    #[test]
    fn a_guard_in_a_nested_group_reaches_through_both_operators() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        // Х = Неопределено ИЛИ ТипЗнч(Х) = Тип("Число") И Ф(Х): `И` binds tighter.
        let x0 = b.path("Х");
        let undefined = b.undefined();
        let is_undefined = b.bin(x0, undefined, BinaryOp::Eq);
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Eq);
        let (call, x) = use_of(&mut b, "Х");
        let and = b.bin(check, call, BinaryOp::And);
        b.bin(is_undefined, and, BinaryOp::Or);
        let base = number_or_undefined(&db);
        assert_eq!(refined_use(&db, &b, x, base), db.number(None, None));
    }

    #[test]
    fn a_positive_check_joined_by_or_proves_nothing_for_the_right_operand() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Eq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(check, call, BinaryOp::Or);
        let base = number_or_undefined(&db);
        assert_eq!(
            refined_use(&db, &b, x, base),
            db.undefined(),
            "reached only when the value is NOT a number"
        );
    }

    #[test]
    fn a_negated_check_joined_by_and_proves_nothing_for_the_right_operand() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Neq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(check, call, BinaryOp::And);
        let base = number_or_undefined(&db);
        assert_eq!(refined_use(&db, &b, x, base), db.undefined());
    }

    #[test]
    fn the_left_operand_and_an_unrelated_variable_are_not_refined() {
        let db = kdb();
        let base = number_or_undefined(&db);

        let mut b = ExprBuilder::new();
        let (call, x) = use_of(&mut b, "Х");
        let check = type_check(&mut b, "Х", "Число", BinaryOp::Eq);
        b.bin(call, check, BinaryOp::And);
        assert_eq!(refined_use(&db, &b, x, base), base, "the operand BEFORE the guard");

        let mut b = ExprBuilder::new();
        let other = type_check(&mut b, "У", "Число", BinaryOp::Eq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(other, call, BinaryOp::And);
        assert_eq!(refined_use(&db, &b, x, base), base, "a guard on another variable");
    }

    #[test]
    fn a_false_and_proves_nothing_about_its_parts() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        // Флаг И Х = Неопределено ИЛИ Ф(Х): the `ИЛИ` right operand is reached when the `И`
        // is false, which says nothing about `Х`.
        let flag = b.path("Флаг");
        let x0 = b.path("Х");
        let undefined = b.undefined();
        let is_undefined = b.bin(x0, undefined, BinaryOp::Eq);
        let and = b.bin(flag, is_undefined, BinaryOp::And);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(and, call, BinaryOp::Or);
        let base = number_or_undefined(&db);
        assert_eq!(refined_use(&db, &b, x, base), base);
    }

    #[test]
    fn a_check_on_an_unresolvable_name_leaves_the_right_operand_unknown() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let check = type_check(&mut b, "Х", UNRESOLVABLE, BinaryOp::Eq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(check, call, BinaryOp::And);
        // Not a union: a type check still fixes the type of a value that carries one.
        assert_eq!(refined_use(&db, &b, x, db.number(None, None)), db.unknown());
    }

    #[test]
    fn a_non_union_is_left_alone_by_a_guard_that_cannot_change_it() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let x0 = b.path("Х");
        let undefined = b.undefined();
        let is_undefined = b.bin(x0, undefined, BinaryOp::Neq);
        let (call, x) = use_of(&mut b, "Х");
        b.bin(is_undefined, call, BinaryOp::And);
        assert_eq!(refined_use(&db, &b, x, db.number(None, None)), db.number(None, None));
    }

    #[test]
    fn apply_guard_is_undefined_true_maps_to_undefined() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::IsUndefined { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.undefined()));
    }

    #[test]
    fn apply_guard_is_undefined_false_narrows_union_minus_undefined() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Х", db.union(vec![db.string(None, false), db.undefined()]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::IsUndefined { var: Name::new("Х") }, false);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_is_not_undefined_false_maps_to_undefined() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::IsNotUndefined { var: Name::new("Х") }, false);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.undefined()));
    }

    #[test]
    fn apply_guard_is_not_undefined_true_narrows_union_minus_undefined() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Х", db.union(vec![db.string(None, false), db.undefined()]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::IsNotUndefined { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_value_filled_true_strips_undefined_and_null() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Х", db.union(vec![db.string(None, false), db.undefined(), db.null()]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_value_filled_true_strips_only_null() {
        let db = kdb();
        let tr =
            transfer_with_bases(&db, &[("Х", db.union(vec![db.number(None, None), db.null()]))]);
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.number(None, None)));
    }

    #[test]
    fn apply_guard_value_filled_false_leaves_overlay_untouched() {
        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Х", db.union(vec![db.string(None, false), db.undefined(), db.null()]))],
        );
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, false);
        assert_eq!(s.get(&Name::new("Х")), None);
    }

    #[test]
    fn apply_guard_value_filled_true_no_witness_in_base_is_noop() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let tr = transfer_with_bases(&db, &[("Х", base)]);
        let mut s = NarrowState::new();
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(s.get(&Name::new("Х")), None);
    }

    #[test]
    fn apply_guard_value_filled_true_after_narrowing_subtracts_from_the_narrowed_set() {
        let db = kdb();
        let base = db.union(vec![db.string(None, false), db.undefined(), db.null()]);
        let tr = transfer_with_bases(&db, &[("Х", base)]);
        let mut s = NarrowState::new();
        // An earlier check already ruled `Null` out; the base still carries it.
        s.narrowed.insert(
            fold_name(&Name::new("Х")),
            arm_set(&db, vec![db.string(None, false), db.undefined()]),
        );
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));

        // The narrowed set has no witness left: the base must not bring them back.
        let mut s = NarrowState::new();
        s.narrowed.insert(fold_name(&Name::new("Х")), arm_set(&db, vec![db.string(None, false)]));
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn apply_guard_not_equal_check_on_an_arm_already_absent_keeps_the_current_arms() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false), db.undefined()]);
        let tr = transfer_with_bases(&db, &[("Х", base)]);
        let mut s = NarrowState::new();
        s.narrowed.insert(
            fold_name(&Name::new("Х")),
            arm_set(&db, vec![db.number(None, None), db.string(None, false)]),
        );
        tr.apply_guard(&mut s, &Guard::IsNotUndefined { var: Name::new("Х") }, true);
        let expected = db.union(vec![db.number(None, None), db.string(None, false)]);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(expected));

        // The same holds for a type check on a name the current set does not carry.
        tr.apply_guard(
            &mut s,
            &Guard::NotTypeCheck { var: Name::new("Х"), type_name: "Дата".to_string() },
            true,
        );
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(expected));
    }

    #[test]
    fn apply_guard_value_filled_true_preserves_prior_overlay_when_no_witness() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let tr = transfer_with_bases(&db, &[("Х", base)]);
        let mut s = NarrowState::new();
        s.narrowed.insert(fold_name(&Name::new("Х")), arm_set(&db, vec![db.string(None, false)]));
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn ty_difference_union_minus_member_collapses_to_singleton() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let arms = ty_difference(&db, &arm_set_from_type_id(&db, base), db.string(None, false));
        assert_eq!(type_id_of_arms(&db, &arms), db.number(None, None));
    }

    #[test]
    fn ty_difference_union_minus_missing_member_returns_whole_union() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let arms =
            ty_difference(&db, &arm_set_from_type_id(&db, base), db.date(DateComponent::DateTime));
        assert_eq!(type_id_of_arms(&db, &arms), base);
    }

    #[test]
    fn ty_difference_multi_member_union_keeps_residue_as_union() {
        let db = kdb();
        let base = db.union(vec![
            db.number(None, None),
            db.string(None, false),
            db.date(DateComponent::DateTime),
        ]);
        let arms = ty_difference(&db, &arm_set_from_type_id(&db, base), db.string(None, false));
        let expected = db.union(vec![db.number(None, None), db.date(DateComponent::DateTime)]);
        assert_eq!(type_id_of_arms(&db, &arms), expected);
    }

    #[test]
    fn ty_difference_non_union_base_returns_unknown() {
        let db = kdb();
        let s = db.string(None, false);
        let n = db.number(None, None);
        let arms = arm_set_from_type_id(&db, s);
        assert_eq!(type_id_of_arms(&db, &ty_difference(&db, &arms, s)), db.unknown());
        // Nothing to subtract: the arm set stays as it is rather than collapsing to unknown.
        assert_eq!(type_id_of_arms(&db, &ty_difference(&db, &arms, n)), s);
    }

    #[test]
    fn ty_difference_unfilled_witnesses_strips_both_undefined_and_null() {
        let db = kdb();
        let base = db.union(vec![db.string(None, false), db.undefined(), db.null()]);
        assert_eq!(
            type_id_of_arms(
                &db,
                &ty_difference_unfilled_witnesses(&db, &arm_set_from_type_id(&db, base))
            ),
            db.string(None, false)
        );
    }

    #[test]
    fn ty_difference_unfilled_witnesses_keeps_other_arms_untouched() {
        let db = kdb();
        let base = db.union(vec![
            db.number(None, None),
            db.string(None, false),
            db.undefined(),
            db.null(),
        ]);
        let expected = db.union(vec![db.number(None, None), db.string(None, false)]);
        assert_eq!(
            type_id_of_arms(
                &db,
                &ty_difference_unfilled_witnesses(&db, &arm_set_from_type_id(&db, base))
            ),
            expected
        );
    }

    #[test]
    fn ty_difference_unfilled_witnesses_single_arm_keeps_filled_and_drops_witness() {
        let db = kdb();
        let s = db.string(None, false);
        let u = db.undefined();
        let unfilled = |id| {
            type_id_of_arms(
                &db,
                &ty_difference_unfilled_witnesses(&db, &arm_set_from_type_id(&db, id)),
            )
        };
        assert_eq!(unfilled(s), s);
        assert_eq!(unfilled(u), db.unknown());
    }

    #[test]
    fn is_unfilled_witness_recognizes_only_undefined_and_null() {
        let db = kdb();
        assert!(is_unfilled_witness(&db, db.undefined()));
        assert!(is_unfilled_witness(&db, db.null()));
        assert!(!is_unfilled_witness(&db, db.string(None, false)));
        assert!(!is_unfilled_witness(&db, db.number(None, None)));
        assert!(!is_unfilled_witness(&db, db.date(DateComponent::DateTime)));
    }

    #[test]
    fn ty_difference_chain_to_exhaustion_stays_sound() {
        let db = kdb();
        let base = db.union(vec![db.number(None, None), db.string(None, false)]);
        let step1 = ty_difference(&db, &arm_set_from_type_id(&db, base), db.number(None, None));
        assert_eq!(type_id_of_arms(&db, &step1), db.string(None, false));
        let step2 = ty_difference(&db, &step1, db.string(None, false));
        assert_eq!(type_id_of_arms(&db, &step2), db.unknown());
    }

    fn shadowed(names: &[&str]) -> FxHashSet<Name> {
        names.iter().map(|name| fold_name(&Name::new(name))).collect()
    }

    /// `ТипЗнч(Х) = Тип("Структура")` and `ЗначениеЗаполнено(Х)`: the guards the callees name.
    #[test]
    fn a_guard_whose_callee_a_declaration_takes_over_is_not_stashed() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let type_of = b.path("ТипЗнч");
        let lhs = b.call(type_of, vec![x]);
        let type_ctor = b.path("Тип");
        let literal = b.string_lit("Структура");
        let rhs = b.call(type_ctor, vec![literal]);
        let type_check = b.bin(lhs, rhs, BinaryOp::Eq);
        let y = b.path("Х");
        let filled = b.path("ЗначениеЗаполнено");
        let value_filled = b.call(filled, vec![y]);

        let db = kdb();
        let stash = |tr: &NarrowingTransfer<'_>, expr: ExprIdx| {
            tr.transfer_expr(ExprId::from_idx(expr), &NarrowState::new(), &b.body).pending_guard
        };
        let blind = transfer_no_bases(&db);
        assert!(stash(&blind, type_check).is_some());
        assert!(stash(&blind, value_filled).is_some());

        // Either callee of the type check being taken over is enough, and the name is matched
        // in any spelling of its case.
        for names in [&["типзнч"][..], &["Тип"][..]] {
            let tr = transfer_no_bases(&db).with_shadowed_guard_callees(shadowed(names));
            assert_eq!(stash(&tr, type_check), None, "{names:?}");
            assert!(stash(&tr, value_filled).is_some(), "{names:?}");
        }
        let tr =
            transfer_no_bases(&db).with_shadowed_guard_callees(shadowed(&["ЗначениеЗаполнено"]));
        assert_eq!(stash(&tr, value_filled), None);
        assert!(stash(&tr, type_check).is_some());
    }

    #[test]
    fn transfer_expr_stashes_recognized_guard() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let und = b.undefined();
        let condition = b.bin(x, und, BinaryOp::Eq);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state = tr.transfer_expr(ExprId::from_idx(condition), &NarrowState::new(), &b.body);
        assert_eq!(state.pending_guard, Some(Guard::IsUndefined { var: Name::new("Х") }));
    }

    #[test]
    fn transfer_expr_non_guard_condition_clears_pending() {
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let one = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let condition = b.bin(x, one, BinaryOp::Gt);

        let mut initial = NarrowState::new();
        initial.pending_guard = Some(Guard::IsUndefined { var: Name::new("Stale") });
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state = tr.transfer_expr(ExprId::from_idx(condition), &initial, &b.body);
        assert!(state.pending_guard.is_none());
    }

    /// A header expression is evaluated through `transfer_expr`: the condition of an `Если`, a
    /// `Пока`, the bounds of a `Для`. A call in it that may write the name back forgets it there.
    #[test]
    fn transfer_expr_forgets_a_name_its_header_may_write_back() {
        let mut b = ExprBuilder::new();
        let condition = b.path("Условие");
        let db = kdb();
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let mut headers = FxHashMap::default();
        headers.insert(condition, vec![fold_name(&Name::new("Х"))].into_boxed_slice());
        let rebound = CallRebound { headers, ..CallRebound::default() };
        let tr = transfer_no_bases(&db).with_call_rebound(rebound);
        let out = tr.transfer_expr(ExprId::from_idx(condition), &state_in, &b.body);
        assert_eq!(out.get(&Name::new("Х")), None);
    }

    /// Control: a header with no write keeps the name, and so does another header of a body that
    /// has one.
    #[test]
    fn transfer_expr_keeps_a_name_no_header_write_names() {
        let mut b = ExprBuilder::new();
        let condition = b.path("Условие");
        let other = b.path("Другое");
        let db = kdb();
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let mut headers = FxHashMap::default();
        headers.insert(condition, vec![fold_name(&Name::new("Х"))].into_boxed_slice());
        let rebound = CallRebound { headers, ..CallRebound::default() };
        let tr = transfer_no_bases(&db).with_call_rebound(rebound);
        let out = tr.transfer_expr(ExprId::from_idx(other), &state_in, &b.body);
        assert_eq!(out.get(&Name::new("Х")), Some(&[db.string(None, false)][..]));
    }

    #[test]
    fn transfer_edge_true_branch_applies_pending_guard() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut state = NarrowState::new();
        state.pending_guard =
            Some(Guard::TypeCheck { var: Name::new("Х"), type_name: "Число".to_string() });
        let out = tr.transfer_edge(CfgEdgeType::TrueBranch, &state);
        assert_eq!(overlay_type_id(&db, &out, "Х"), Some(db.number(None, None)));
        assert!(out.pending_guard.is_none(), "guard must be consumed");
    }

    #[test]
    fn transfer_edge_false_branch_applies_pending_guard() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut state = NarrowState::new();
        state.pending_guard = Some(Guard::IsNotUndefined { var: Name::new("Х") });
        let out = tr.transfer_edge(CfgEdgeType::FalseBranch, &state);
        assert_eq!(overlay_type_id(&db, &out, "Х"), Some(db.undefined()));
        assert!(out.pending_guard.is_none());
    }

    #[test]
    fn transfer_edge_direct_clears_pending_without_applying() {
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let mut state = state_with(&db, &[("Х", db.string(None, false))]);
        state.pending_guard = Some(Guard::IsUndefined { var: Name::new("Х") });
        let out = tr.transfer_edge(CfgEdgeType::Unconditional, &state);
        assert_eq!(
            overlay_type_id(&db, &out, "Х"),
            Some(db.string(None, false)),
            "narrowing must be untouched"
        );
        assert!(out.pending_guard.is_none(), "guard must be cleared on an unconditional edge");
    }

    #[test]
    fn transfer_stmt_assign_from_untyped_rhs_drops_narrowed_entry() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let y_val = b.path("Y");
        let assign = b.assign(x_tgt, y_val);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(state_out.get(&Name::new("Х")), None);
    }

    #[test]
    fn transfer_stmt_assign_to_non_path_preserves_narrowed() {
        let mut b = ExprBuilder::new();
        let obj = b.path("Объект");
        let target = b.alloc(Expr::Field { base: obj, field: Name::new("Поле") });
        let one = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let assign = b.assign(target, one);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn transfer_stmt_assign_number_literal_records_number() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let num = b.alloc(Expr::Literal(Literal::Number(42.0.try_into().unwrap())));
        let assign = b.assign(x_tgt, num);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.number(None, None)));
    }

    #[test]
    fn transfer_stmt_assign_string_literal_records_string() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let s = b.string_lit("hello");
        let assign = b.assign(x_tgt, s);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn transfer_stmt_assign_undefined_literal_records_undefined() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let und = b.undefined();
        let assign = b.assign(x_tgt, und);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.undefined()));
    }

    #[test]
    fn transfer_stmt_assign_bool_literal_records_boolean() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let v = b.alloc(Expr::Literal(Literal::Bool(true)));
        let assign = b.assign(x_tgt, v);
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &out, "Х"), Some(db.boolean()));
    }

    #[test]
    fn transfer_stmt_assign_date_literal_records_date() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let v = b.alloc(Expr::Literal(Literal::Date("20260101".into())));
        let assign = b.assign(x_tgt, v);
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &out, "Х"), Some(db.date(DateComponent::DateTime)));
    }

    #[test]
    fn transfer_stmt_assign_null_literal_records_null() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let v = b.alloc(Expr::Literal(Literal::Null));
        let assign = b.assign(x_tgt, v);
        let db = kdb();
        let tr = transfer_no_bases(&db);
        let out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &out, "Х"), Some(db.null()));
    }

    #[test]
    fn transfer_stmt_assign_from_base_typed_rhs_records_base_type() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let y_val = b.path("Y");
        let assign = b.assign(x_tgt, y_val);

        let db = kdb();
        let tr = transfer_with_bases(&db, &[("Y", db.number(None, None))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &NarrowState::new(), &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.number(None, None)));
    }

    #[test]
    fn transfer_stmt_assign_from_narrowed_rhs_prefers_overlay_over_base() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let y_val = b.path("Y");
        let assign = b.assign(x_tgt, y_val);

        let db = kdb();
        let tr = transfer_with_bases(
            &db,
            &[("Y", db.union(vec![db.number(None, None), db.string(None, false)]))],
        );
        let state_in = state_with(&db, &[("Y", db.string(None, false))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.string(None, false)));
    }

    #[test]
    fn transfer_stmt_assign_from_complex_rhs_drops_entry() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let y = b.path("Y");
        let one = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let sum = b.bin(y, one, BinaryOp::Add);
        let assign = b.assign(x_tgt, sum);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_in = state_with(&db, &[("Х", db.string(None, false))]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(state_out.get(&Name::new("Х")), None);
    }

    #[test]
    fn transfer_stmt_assign_literal_does_not_touch_unrelated_entries() {
        let mut b = ExprBuilder::new();
        let x_tgt = b.path("Х");
        let num = b.alloc(Expr::Literal(Literal::Number(7.0.try_into().unwrap())));
        let assign = b.assign(x_tgt, num);

        let db = kdb();
        let tr = transfer_no_bases(&db);
        let state_in = state_with(&db, &[("Х", db.string(None, false)), ("Y", db.boolean())]);
        let state_out = tr.transfer_stmt(assign.into_raw(), &state_in, &b.body);
        assert_eq!(overlay_type_id(&db, &state_out, "Y"), Some(db.boolean()));
        assert_eq!(overlay_type_id(&db, &state_out, "Х"), Some(db.number(None, None)));
    }

    #[test]
    fn e2e_if_type_check_narrows_then_block() {
        let mut b = ExprBuilder::new();

        let x_arg = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![x_arg]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let x_tgt = b.path("Х");
        let x_val = b.path("Х");
        let assign = b.assign(x_tgt, x_val);

        let if_stmt = b.if_then(condition, assign);
        b.set_top_level(vec![if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let result = narrow_own_graph(&db, body, FxHashMap::default())
            .expect("narrowing analysis must converge");
        let cfg = result.cfg();

        use cfg::CfgVertex;
        let cond_idx = cfg
            .vertices()
            .find(|(_, v)| matches!(v, CfgVertex::Conditional(_)))
            .map(|(idx, _)| idx)
            .expect("CFG must contain a Conditional vertex for the Если");

        let then_block_idx = cfg
            .outgoing_edges(cond_idx)
            .find(|(_, kind)| **kind == CfgEdgeType::TrueBranch)
            .map(|(idx, _)| idx)
            .expect("Conditional vertex must have a TrueBranch successor");

        let then_in = result
            .block_in(then_block_idx)
            .expect("then-block must have an IN state after solving");
        assert_eq!(
            overlay_type_id(&db, then_in, "Х"),
            Some(db.string(None, false)),
            "IN[then-block] must carry Х → String after TrueBranch narrowing, got {then_in:?}"
        );
    }

    #[test]
    fn e2e_if_type_check_else_branch_narrows_union_complement() {
        let mut b = ExprBuilder::new();

        let x_arg = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![x_arg]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let x_tgt_then = b.path("Х");
        let x_val_then = b.path("Х");
        let assign_then = b.assign(x_tgt_then, x_val_then);

        let x_tgt_else = b.path("Х");
        let x_val_else = b.path("Х");
        let assign_else = b.assign(x_tgt_else, x_val_else);

        let if_stmt = b.if_then_else(condition, assign_then, assign_else);
        b.set_top_level(vec![if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let mut bases = FxHashMap::default();
        bases.insert(
            fold_name(&Name::new("Х")),
            db.union(vec![db.number(None, None), db.string(None, false)]),
        );
        let result = narrow_own_graph(&db, body, bases).expect("narrowing analysis must converge");
        let cfg = result.cfg();

        use cfg::CfgVertex;
        let cond_idx = cfg
            .vertices()
            .find(|(_, v)| matches!(v, CfgVertex::Conditional(_)))
            .map(|(idx, _)| idx)
            .expect("CFG must contain a Conditional vertex for the Если");

        let else_block_idx = cfg
            .outgoing_edges(cond_idx)
            .find(|(_, kind)| **kind == CfgEdgeType::FalseBranch)
            .map(|(idx, _)| idx)
            .expect("Conditional vertex must have a FalseBranch successor");

        let else_in = result
            .block_in(else_block_idx)
            .expect("else-block must have an IN state after solving");
        assert_eq!(
            overlay_type_id(&db, else_in, "Х"),
            Some(db.number(None, None)),
            "IN[else-block] must carry Х → Number (= Union(Number, String) \\ String), got {else_in:?}"
        );
    }

    #[test]
    fn e2e_reassignment_in_then_block_records_new_type_in_out_state() {
        let mut b = ExprBuilder::new();

        let x_arg = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![x_arg]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let x_tgt = b.path("Х");
        let num = b.alloc(Expr::Literal(Literal::Number(42.0.try_into().unwrap())));
        let assign = b.assign(x_tgt, num);

        let if_stmt = b.if_then(condition, assign);
        b.set_top_level(vec![if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let result = narrow_own_graph(&db, body, FxHashMap::default())
            .expect("narrowing analysis must converge");
        let cfg = result.cfg();

        use cfg::CfgVertex;
        let cond_idx = cfg
            .vertices()
            .find(|(_, v)| matches!(v, CfgVertex::Conditional(_)))
            .map(|(idx, _)| idx)
            .expect("CFG must contain a Conditional vertex for the Если");

        let then_block_idx = cfg
            .outgoing_edges(cond_idx)
            .find(|(_, kind)| **kind == CfgEdgeType::TrueBranch)
            .map(|(idx, _)| idx)
            .expect("Conditional vertex must have a TrueBranch successor");

        let then_in = result
            .block_in(then_block_idx)
            .expect("then-block must have an IN state after solving");
        assert_eq!(
            overlay_type_id(&db, then_in, "Х"),
            Some(db.string(None, false)),
            "IN[then-block] carries guard narrowing, got {then_in:?}"
        );

        let then_out = result
            .block_out(then_block_idx)
            .expect("then-block must have an OUT state after solving");
        assert_eq!(
            overlay_type_id(&db, then_out, "Х"),
            Some(db.number(None, None)),
            "OUT[then-block] must reflect the Х = 42 reassignment, got {then_out:?}"
        );
    }

    #[test]
    fn e2e_one_sided_reassignment_does_not_leak_past_merge() {
        let mut b = ExprBuilder::new();

        let x_arg = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![x_arg]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let x_tgt = b.path("Х");
        let num = b.alloc(Expr::Literal(Literal::Number(42.0.try_into().unwrap())));
        let assign = b.assign(x_tgt, num);

        let if_stmt = b.if_then(condition, assign);
        b.set_top_level(vec![if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let result = narrow_own_graph(&db, body, FxHashMap::default())
            .expect("narrowing analysis must converge");
        let cfg = result.cfg();

        use cfg::CfgVertex;
        let exit_idx = cfg
            .vertices()
            .find(|(_, v)| matches!(v, CfgVertex::Exit))
            .map(|(idx, _)| idx)
            .expect("CFG must contain an Exit vertex");

        let exit_in =
            result.block_in(exit_idx).expect("Exit vertex must have an IN state after solving");
        assert_eq!(
            exit_in.get(&Name::new("Х")),
            None,
            "one-sided `Х → Number` must NOT survive the post-КонецЕсли merge, got {exit_in:?}"
        );
    }

    struct NarrowProbe {
        db: InMemoryDb,
        result: NarrowSolution,
        body: Body,
        then_body_path: ExprIdx,
        else_body_path: Option<ExprIdx>,
    }

    fn build_probe_if_then_else(
        bases: impl FnOnce(&dyn TypeKernelDb) -> FxHashMap<Name, TypeId>,
    ) -> NarrowProbe {
        let db = kdb();
        let bases = bases(&db);
        let mut b = ExprBuilder::new();

        let receiver = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![receiver]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let then_lhs = b.path("Х");
        let then_body_path = b.path("Х");
        let then_assign = b.assign(then_lhs, then_body_path);

        let else_lhs = b.path("Х");
        let else_body_path = b.path("Х");
        let else_assign = b.assign(else_lhs, else_body_path);

        let if_stmt = b.if_then_else(condition, then_assign, else_assign);
        b.set_top_level(vec![if_stmt]);

        let body = b.body.clone();
        let result =
            narrow_own_graph(&db, body.clone(), bases).expect("narrowing analysis must converge");
        NarrowProbe { db, result, body, then_body_path, else_body_path: Some(else_body_path) }
    }

    fn build_probe_if_then_only() -> NarrowProbe {
        let db = kdb();
        let mut b = ExprBuilder::new();

        let receiver = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![receiver]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let then_lhs = b.path("Х");
        let then_body_path = b.path("Х");
        let then_assign = b.assign(then_lhs, then_body_path);

        let if_stmt = b.if_then(condition, then_assign);
        b.set_top_level(vec![if_stmt]);

        let body = b.body.clone();
        let result = narrow_own_graph(&db, body.clone(), FxHashMap::default())
            .expect("narrowing analysis must converge");
        NarrowProbe { db, result, body, then_body_path, else_body_path: None }
    }

    #[test]
    fn narrowed_type_at_guard_receiver_returns_pre_narrow() {
        let mut b = ExprBuilder::new();

        let pre_target = b.path("Х");
        let num42 = b.alloc(Expr::Literal(Literal::Number(42.0.try_into().unwrap())));
        let pre_assign = b.assign(pre_target, num42);

        let receiver = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![receiver]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let then_lhs = b.path("Х");
        let then_rhs = b.path("Х");
        let then_assign = b.assign(then_lhs, then_rhs);
        let if_stmt = b.if_then(condition, then_assign);

        b.set_top_level(vec![pre_assign, if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let result = narrow_own_graph(&db, body, FxHashMap::default())
            .expect("narrowing analysis must converge");

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body,receiver, &Name::new("Х")),
            Some(db.number(None, None)),
            "receiver must see pre-narrow overlay (Х → Number from prior assign), NOT the post-narrow String from the guard"
        );

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body, then_rhs, &Name::new("Х")),
            Some(db.string(None, false)),
            "then-body Х must see the guard's narrowing to Строка"
        );
    }

    #[test]
    fn narrowed_type_at_then_body_sees_narrowed() {
        let probe = build_probe_if_then_else(|_| FxHashMap::default());
        let expected = probe.db.string(None, false);
        assert_eq!(
            narrowed_type_at(
                &probe.db,
                &probe.result,
                &probe.body,
                probe.then_body_path,
                &Name::new("Х")
            ),
            Some(expected),
            "then-body Х must carry the TrueBranch narrowing Х → Строка"
        );
    }

    #[test]
    fn narrowed_type_at_else_body_sees_complement() {
        let probe = build_probe_if_then_else(|db| {
            let mut bases = FxHashMap::default();
            bases.insert(
                fold_name(&Name::new("Х")),
                db.union(vec![db.number(None, None), db.string(None, false)]),
            );
            bases
        });
        let else_expr = probe.else_body_path.expect("else branch is present");
        assert_eq!(
            narrowed_type_at(&probe.db, &probe.result, &probe.body,else_expr, &Name::new("Х")),
            Some(probe.db.number(None, None)),
            "else-body Х must carry the FalseBranch complement Union(Number,String) \\ String = Number"
        );
    }

    #[test]
    fn narrowed_type_at_untouched_var_returns_none() {
        let probe = build_probe_if_then_else(|_| FxHashMap::default());
        assert_eq!(
            narrowed_type_at(
                &probe.db,
                &probe.result,
                &probe.body,
                probe.then_body_path,
                &Name::new("Y")
            ),
            None,
            "unrelated variable Y must not pick up any narrowing"
        );
    }

    #[test]
    fn narrowed_type_at_after_konec_esli_drops_one_sided_narrowing() {
        use cfg::CfgVertex;

        let probe = build_probe_if_then_only();
        let cfg = probe.result.cfg();
        let exit_idx = cfg
            .vertices()
            .find(|(_, v)| matches!(v, CfgVertex::Exit))
            .map(|(idx, _)| idx)
            .expect("CFG must contain an Exit vertex");
        let exit_in = probe.result.block_in(exit_idx).expect("Exit IN must be populated");
        assert_eq!(
            exit_in.get(&Name::new("Х")),
            None,
            "one-sided narrowing Х → Строка must drop at post-КонецЕсли merge (intersection join)"
        );
    }

    #[test]
    fn narrowed_type_at_missing_expr_returns_none() {
        let probe = build_probe_if_then_else(|_| FxHashMap::default());
        let stray_expr = Idx::<Expr>::from_raw(RawIdx::from(u32::MAX - 1));
        assert_eq!(
            narrowed_type_at(&probe.db, &probe.result, &probe.body, stray_expr, &Name::new("Х")),
            None,
            "expression not reachable from any CFG vertex must return None"
        );
    }

    #[test]
    fn narrowed_type_at_elsif_condition_receiver_sees_pre_narrow() {
        let mut b = ExprBuilder::new();

        let x1 = b.path("Х");
        let typznc1 = b.path("ТипЗнч");
        let lhs1 = b.call(typznc1, vec![x1]);
        let tip1 = b.path("Тип");
        let s1 = b.string_lit("Строка");
        let rhs1 = b.call(tip1, vec![s1]);
        let cond1 = b.bin(lhs1, rhs1, BinaryOp::Eq);

        let then_lhs = b.path("Х");
        let then_rhs = b.path("Х");
        let then_assign = b.assign(then_lhs, then_rhs);

        let elsif_receiver = b.path("Х");
        let typznc2 = b.path("ТипЗнч");
        let lhs2 = b.call(typznc2, vec![elsif_receiver]);
        let tip2 = b.path("Тип");
        let s2 = b.string_lit("Дата");
        let rhs2 = b.call(tip2, vec![s2]);
        let cond2 = b.bin(lhs2, rhs2, BinaryOp::Eq);

        let elsif_lhs = b.path("Х");
        let elsif_rhs = b.path("Х");
        let elsif_assign = b.assign(elsif_lhs, elsif_rhs);

        let if_stmt = b.if_then_elsif(cond1, then_assign, cond2, elsif_assign);
        b.set_top_level(vec![if_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let mut bases = FxHashMap::default();
        bases.insert(
            fold_name(&Name::new("Х")),
            db.union(vec![db.number(None, None), db.string(None, false)]),
        );
        let result = narrow_own_graph(&db, body, bases).expect("narrowing analysis must converge");

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body,elsif_receiver, &Name::new("Х")),
            Some(db.number(None, None)),
            "elsif-condition receiver must see the FalseBranch-complement from the first Conditional (Number), not its own elsif narrowing target (Дата)"
        );

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body, elsif_rhs, &Name::new("Х")),
            Some(db.date(DateComponent::DateTime)),
            "elsif then-body Х must see the TrueBranch narrowing to Дата"
        );
    }

    #[test]
    fn narrowed_type_at_while_condition_receiver_sees_pre_narrow() {
        let mut b = ExprBuilder::new();

        let pre_target = b.path("Х");
        let num42 = b.alloc(Expr::Literal(Literal::Number(42.0.try_into().unwrap())));
        let pre_assign = b.assign(pre_target, num42);

        let receiver = b.path("Х");
        let typznc = b.path("ТипЗнч");
        let lhs = b.call(typznc, vec![receiver]);
        let tip = b.path("Тип");
        let s = b.string_lit("Строка");
        let rhs = b.call(tip, vec![s]);
        let condition = b.bin(lhs, rhs, BinaryOp::Eq);

        let body_lhs = b.path("Х");
        let body_rhs = b.path("Х");
        let body_assign = b.assign(body_lhs, body_rhs);

        let while_stmt = b.while_stmt(condition, body_assign);
        b.set_top_level(vec![pre_assign, while_stmt]);

        let db = kdb();
        let body = b.body.clone();
        let result = narrow_own_graph(&db, body, FxHashMap::default())
            .expect("narrowing analysis must converge");

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body,receiver, &Name::new("Х")),
            Some(db.union(vec![db.number(None, None), db.string(None, false)])),
            "while-condition receiver must see the merged pre-narrow overlay Union(Number, String), not either side in isolation"
        );

        assert_eq!(
            narrowed_type_at(&db, &result, &b.body, body_rhs, &Name::new("Х")),
            Some(db.string(None, false)),
            "while-body Х must see the TrueBranch narrowing to Строка"
        );
    }
}

#[cfg(test)]
mod branch_guard_tests {
    use super::*;
    use bsl_types::testing::InMemoryDb;
    use hir_def::hir::IfStmt;

    /// `Если Х = Неопределено Тогда <then> ИначеЕсли Х = Неопределено Тогда <elsif>
    /// Иначе <else> КонецЕсли`, with a `Продолжить` standing in for each branch body.
    struct IfFixture {
        body: Body,
        if_stmt: StmtIdx,
        then_stmt: StmtIdx,
        elsif_stmt: StmtIdx,
        else_stmt: StmtIdx,
    }

    fn undefined_compare(body: &mut Body, var: &str) -> ExprIdx {
        let lhs = body.alloc_expr(Expr::Path(Name::new(var))).to_idx();
        let rhs = body.alloc_expr(Expr::Literal(Literal::Undefined)).to_idx();
        body.alloc_expr(Expr::BinaryOp { lhs, rhs, op: BinaryOp::Eq }).to_idx()
    }

    fn if_fixture() -> IfFixture {
        let mut body = Body::default();
        let condition = undefined_compare(&mut body, "Х");
        let elsif_condition = undefined_compare(&mut body, "Х");
        let then_stmt = body.alloc_stmt(Stmt::Continue).to_idx();
        let elsif_stmt = body.alloc_stmt(Stmt::Continue).to_idx();
        let else_stmt = body.alloc_stmt(Stmt::Continue).to_idx();
        let if_stmt = body
            .alloc_stmt(Stmt::If(Box::new(IfStmt {
                condition,
                then_branch: Box::new([then_stmt]),
                elsif_branches: Box::new([(elsif_condition, Box::new([elsif_stmt]) as Box<[_]>)]),
                else_branch: Some(Box::new([else_stmt])),
            })))
            .to_idx();
        body.set_body_stmts(Box::new([if_stmt]));
        IfFixture { body, if_stmt, then_stmt, elsif_stmt, else_stmt }
    }

    fn guards_at(fixture: &IfFixture, stmt: StmtIdx) -> Vec<BranchGuard> {
        branch_guards_for_stmt(&fixture.body, hir_def::StmtId::from_idx(stmt))
    }

    #[test]
    fn then_branch_takes_the_condition_as_proven() {
        let fixture = if_fixture();
        let guards = guards_at(&fixture, fixture.then_stmt);
        assert_eq!(guards.len(), 1);
        assert!(guards[0].on_true);
        assert_eq!(guards[0].if_stmt, fixture.if_stmt);
        assert!(matches!(guards[0].guard, Guard::IsUndefined { .. }));
    }

    #[test]
    fn else_branch_takes_every_earlier_condition_as_refuted() {
        let fixture = if_fixture();
        let guards = guards_at(&fixture, fixture.else_stmt);
        assert_eq!(guards.len(), 2);
        assert!(guards.iter().all(|g| !g.on_true));
    }

    #[test]
    fn elsif_branch_refutes_the_earlier_condition_and_proves_its_own() {
        let fixture = if_fixture();
        let guards = guards_at(&fixture, fixture.elsif_stmt);
        assert_eq!(guards.iter().map(|g| g.on_true).collect::<Vec<_>>(), vec![false, true]);
    }

    #[test]
    fn a_statement_outside_the_if_is_guarded_by_nothing() {
        let mut fixture = if_fixture();
        let after = fixture.body.alloc_stmt(Stmt::Continue).to_idx();
        fixture.body.set_body_stmts(Box::new([fixture.if_stmt, after]));
        assert!(guards_at(&fixture, after).is_empty());
    }

    /// The `Если` of the reported ERP shape sits inside `Для Каждого … Цикл`.
    #[test]
    fn guards_are_found_through_an_enclosing_loop() {
        let mut fixture = if_fixture();
        let collection = fixture.body.alloc_expr(Expr::Path(Name::new("Массив"))).to_idx();
        let var = fixture.body.bindings_mut().alloc(hir_def::hir::Binding::var(Name::new("Э")));
        let loop_stmt = fixture
            .body
            .alloc_stmt(Stmt::ForEach { var, collection, body: Box::new([fixture.if_stmt]) })
            .to_idx();
        fixture.body.set_body_stmts(Box::new([loop_stmt]));
        assert_eq!(guards_at(&fixture, fixture.else_stmt).len(), 2);
    }

    #[test]
    fn stmt_covers_stmt_sees_a_branch_statement_but_not_a_sibling() {
        let mut fixture = if_fixture();
        let after = fixture.body.alloc_stmt(Stmt::Continue).to_idx();
        fixture.body.set_body_stmts(Box::new([fixture.if_stmt, after]));
        assert!(stmt_covers_stmt(&fixture.body, fixture.if_stmt, fixture.else_stmt));
        assert!(!stmt_covers_stmt(&fixture.body, fixture.if_stmt, after));
    }

    fn is_undefined_guard() -> Guard {
        Guard::IsUndefined { var: Name::new("Х") }
    }

    #[test]
    fn refuted_undefined_check_rules_out_a_confident_undefined() {
        let db = InMemoryDb::new();
        let undefined = db.undefined();
        assert_eq!(
            apply_branch_guard(&db, &is_undefined_guard(), false, undefined),
            GuardVerdict::Contradicted
        );
        assert_eq!(
            apply_branch_guard(
                &db,
                &Guard::IsNotUndefined { var: Name::new("Х") },
                true,
                undefined
            ),
            GuardVerdict::Contradicted
        );
    }

    #[test]
    fn refuted_undefined_check_leaves_a_type_that_never_was_undefined() {
        let db = InMemoryDb::new();
        assert_eq!(
            apply_branch_guard(&db, &is_undefined_guard(), false, db.boolean()),
            GuardVerdict::NoInformation
        );
    }

    #[test]
    fn refuted_undefined_check_drops_only_the_undefined_arm_of_a_union() {
        let db = InMemoryDb::new();
        let union = db.union(vec![db.undefined(), db.boolean()]);
        assert_eq!(
            apply_branch_guard(&db, &is_undefined_guard(), false, union),
            GuardVerdict::Narrowed(db.boolean())
        );
    }

    #[test]
    fn an_untyped_receiver_is_never_contradicted() {
        let db = InMemoryDb::new();
        for ty in [db.unknown(), db.any(), db.never()] {
            assert_eq!(
                apply_branch_guard(&db, &is_undefined_guard(), false, ty),
                GuardVerdict::NoInformation
            );
        }
    }

    #[test]
    fn value_filled_rules_out_undefined_only_where_it_holds() {
        let db = InMemoryDb::new();
        let guard = Guard::ValueFilled { var: Name::new("Х") };
        assert_eq!(
            apply_branch_guard(&db, &guard, true, db.undefined()),
            GuardVerdict::Contradicted
        );
        assert_eq!(
            apply_branch_guard(&db, &guard, false, db.undefined()),
            GuardVerdict::NoInformation
        );
    }

    #[test]
    fn a_type_check_rules_out_nothing() {
        let db = InMemoryDb::new();
        let guard = Guard::TypeCheck { var: Name::new("Х"), type_name: "Массив".to_owned() };
        for on_true in [true, false] {
            assert_eq!(
                apply_branch_guard(&db, &guard, on_true, db.undefined()),
                GuardVerdict::NoInformation
            );
        }
    }
}
