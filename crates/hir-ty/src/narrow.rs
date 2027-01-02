mod branch_guards;
mod call_rebound;
mod expr_guards;
mod expr_index;
mod solution;
mod transfer;

use dataflow::Lattice;
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, Literal, Stmt};
use hir_def::{ExprId, Name};

use bsl_types::builders::Builders;
use bsl_types::intern::TypeKernelDb;
use bsl_types::kind::{TypeId, TypeKind};

use crate::lower::builtin_names::bare_name_to_typeid;
use la_arena::Idx;
#[cfg(test)]
use la_arena::RawIdx;
use rustc_hash::{FxHashMap, FxHashSet};

#[cfg(test)]
use cfg::CfgEdgeType;
#[cfg(test)]
use dataflow::Transfer;
#[cfg(test)]
use hir_def::IdConversion;
#[cfg(test)]
use std::sync::Arc;

pub(crate) use crate::narrow_queries::shadowed_guard_callees_with_base;
pub use crate::narrow_queries::{
    method_narrow_query, module_code_narrow_query, narrow_query, set_narrow_lru_capacity,
};
pub(crate) use branch_guards::GuardToReadRegion;
pub use branch_guards::{
    apply_branch_guard, branch_guards_for_stmt, stmt_covers_stmt, BranchGuard, GuardClause,
    GuardVerdict,
};
pub(crate) use call_rebound::is_pure_state_free_platform_global;
#[cfg(test)]
use call_rebound::CallRebound;
pub(crate) use expr_guards::{
    containing_expr_root, expr_has_matching_call_before_read, expr_has_mutating_call_before_read,
    expr_rebound_before_read, refine_by_expr_guards,
};
pub use expr_guards::{
    narrow_or_base, narrowed_type_at, refine_by_short_circuit_guard, refine_by_ternary_guard,
};
pub(crate) use expr_index::expr_covers_expr;
pub use expr_index::NarrowExprIndex;
pub use solution::{narrow_body, NarrowSolution};
pub(crate) use solution::{narrow_from_infer, BlockVarDeltas};
#[cfg(test)]
use transfer::NarrowingTransfer;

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
    if body.is_await_expression(expr) {
        return None;
    }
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

/// What the flow currently knows about one variable.
///
/// Ordered as a finite-height join-semilattice with `Opaque([])` at the top:
/// - `Narrowed(A) ⊔ Narrowed(B) = Narrowed(A ∪ B)`
/// - `Narrowed(_) ⊔ Unknown = Unknown`
/// - `(Narrowed(_) | Unknown) ⊔ Absent = Absent`
/// - `Opaque(A) ⊔ Narrowed(B) = Opaque(A ∪ B)` (when `A` is non-empty)
/// - `Opaque(A) ⊔ Opaque(B) = Opaque(A ∪ B)` (when both are non-empty)
/// - `Opaque(_) ⊔ (Unknown | Absent | Opaque([])) = Opaque([])`
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NarrowValue {
    /// Flow-proven runtime arms; surfaced by `narrowed_type_at`.
    Narrowed(Box<[TypeId]>),
    /// Checked against an unresolvable type name; surfaced as `db.unknown()`.
    Unknown,
    /// Unmodified entry type seeded from `base_types`: never surfaced as a narrowing on its own,
    /// copied to `Narrowed(arms)` on direct assignment (`Х = Y`), and joined with one-sided writes
    /// into `Opaque(base ∪ assigned)` so overwrites never collapse back to the stale base type.
    Base(Box<[TypeId]>),
    /// Overwritten by an expression whose type narrowing does not project directly
    /// (constructor, call, loop variable, by-ref call, property output, form property).
    /// Never surfaced by `narrowed_type_at`, never copied as a narrowed type, and blocks
    /// fallback to the flow-insensitive `base_types`; non-empty arms carry the known runtime
    /// arms so a subsequent guard can confirm or subtract against them.
    Opaque(Box<[TypeId]>),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct VarSnapshot {
    narrowed: FxHashMap<Name, NarrowValue>,
    not_undefined: FxHashSet<Name>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NarrowState {
    pub(crate) narrowed: FxHashMap<Name, NarrowValue>,
    /// Orthogonal must-analysis: folded variable names proven `<> Неопределено` along every
    /// executable path since the last possible write/rebind. Joined by set intersection.
    pub(crate) not_undefined: FxHashSet<Name>,
    pending_guard: Option<Guard>,
    /// Branch decision set on a `CfgVertex::PreprocCondition` for the active compilation
    /// environment class: `Some(true)` prunes `FalseBranch`, `Some(false)` prunes `TrueBranch`.
    /// Consumed and cleared on every outgoing edge.
    pending_preproc: Option<bool>,
    /// Bottom of the lattice: the state arriving over an unexecutable edge (the
    /// fall-through from a branch every path of which returned or raised, or a
    /// pruned preprocessor branch). Joining with it is identity.
    unreachable: bool,
    /// State accumulated from points in the current vertex that may actually raise an
    /// exception (before any direct assignment completes, skipping non-raising assignments).
    /// Consumed by `transfer_edge(CfgEdgeType::Exception)` and cleared on every edge.
    exceptional: Option<VarSnapshot>,
    /// State before binding the loop variable at a `Для Каждого` header: carried along the
    /// `FalseBranch` exit when the collection yields no further element. Cleared on every edge.
    skipped: Option<VarSnapshot>,
}

impl NarrowState {
    pub fn new() -> Self {
        Self::default()
    }

    fn from_base_types(db: &dyn TypeKernelDb, base_types: &FxHashMap<Name, TypeId>) -> Self {
        let mut state = Self::new();
        for (name, &tid) in base_types {
            let arms = arm_set_from_type_id(db, tid);
            if !arms.is_empty() {
                state.narrowed.insert(name.clone(), NarrowValue::Base(arms));
            }
        }
        state
    }

    fn unreachable_bottom() -> Self {
        Self { unreachable: true, ..Self::default() }
    }

    pub fn get(&self, name: &Name) -> Option<&[TypeId]> {
        narrow_value_arms(self.narrowed.get(&fold_name(name))?)
    }

    pub fn len(&self) -> usize {
        self.narrowed
            .values()
            .filter(|v| !matches!(v, NarrowValue::Opaque(_) | NarrowValue::Base(_)))
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn narrow_value_arms(val: &NarrowValue) -> Option<&[TypeId]> {
    match val {
        NarrowValue::Narrowed(arms) => Some(&arms[..]),
        NarrowValue::Unknown => Some(&[]),
        NarrowValue::Base(_) | NarrowValue::Opaque(_) => None,
    }
}

fn merge_narrow_maps(
    a: &FxHashMap<Name, NarrowValue>,
    b: &FxHashMap<Name, NarrowValue>,
) -> FxHashMap<Name, NarrowValue> {
    let mut narrowed = FxHashMap::default();
    for (k, v_a) in a {
        if let Some(joined) = join_narrow_values(Some(v_a), b.get(k)) {
            narrowed.insert(k.clone(), joined);
        }
    }
    for (k, v_b) in b {
        if !a.contains_key(k) {
            if let Some(joined) = join_narrow_values(None, Some(v_b)) {
                narrowed.insert(k.clone(), joined);
            }
        }
    }
    narrowed
}

pub(crate) fn join_narrow_values(
    a: Option<&NarrowValue>,
    b: Option<&NarrowValue>,
) -> Option<NarrowValue> {
    match (a, b) {
        (None, None) => None,
        (Some(NarrowValue::Opaque(_) | NarrowValue::Base(_)), None)
        | (None, Some(NarrowValue::Opaque(_) | NarrowValue::Base(_)))
        | (Some(NarrowValue::Opaque(_) | NarrowValue::Base(_)), Some(NarrowValue::Unknown))
        | (Some(NarrowValue::Unknown), Some(NarrowValue::Opaque(_) | NarrowValue::Base(_))) => {
            Some(NarrowValue::Opaque(Box::new([])))
        }
        (Some(NarrowValue::Base(x)), Some(NarrowValue::Base(y))) => {
            Some(NarrowValue::Base(merge_arm_sets(x, y)))
        }
        (
            Some(NarrowValue::Opaque(x) | NarrowValue::Base(x)),
            Some(NarrowValue::Opaque(y) | NarrowValue::Base(y)),
        ) => {
            if x.is_empty() || y.is_empty() {
                Some(NarrowValue::Opaque(Box::new([])))
            } else {
                Some(NarrowValue::Opaque(merge_arm_sets(x, y)))
            }
        }
        (Some(NarrowValue::Opaque(o) | NarrowValue::Base(o)), Some(NarrowValue::Narrowed(n)))
        | (Some(NarrowValue::Narrowed(n)), Some(NarrowValue::Opaque(o) | NarrowValue::Base(o))) => {
            if o.is_empty() {
                Some(NarrowValue::Opaque(Box::new([])))
            } else {
                Some(NarrowValue::Opaque(merge_arm_sets(o, n)))
            }
        }
        (Some(NarrowValue::Narrowed(x)), Some(NarrowValue::Narrowed(y))) => {
            Some(NarrowValue::Narrowed(merge_arm_sets(x, y)))
        }
        (Some(NarrowValue::Unknown), Some(NarrowValue::Narrowed(_) | NarrowValue::Unknown))
        | (Some(NarrowValue::Narrowed(_)), Some(NarrowValue::Unknown)) => {
            Some(NarrowValue::Unknown)
        }
        (Some(NarrowValue::Narrowed(_) | NarrowValue::Unknown), None)
        | (None, Some(NarrowValue::Narrowed(_) | NarrowValue::Unknown)) => None,
    }
}

fn intersect_name_sets(a: &FxHashSet<Name>, b: &FxHashSet<Name>) -> FxHashSet<Name> {
    if a.len() <= b.len() {
        a.iter().filter(|k| b.contains(*k)).cloned().collect()
    } else {
        b.iter().filter(|k| a.contains(*k)).cloned().collect()
    }
}

fn merge_snapshots(
    prev: &VarSnapshot,
    narrowed: &FxHashMap<Name, NarrowValue>,
    not_undefined: &FxHashSet<Name>,
) -> VarSnapshot {
    VarSnapshot {
        narrowed: merge_narrow_maps(&prev.narrowed, narrowed),
        not_undefined: intersect_name_sets(&prev.not_undefined, not_undefined),
    }
}

impl Lattice for NarrowState {
    fn join(&self, other: &Self) -> Self {
        if self.unreachable {
            return NarrowState {
                narrowed: other.narrowed.clone(),
                not_undefined: other.not_undefined.clone(),
                pending_guard: None,
                pending_preproc: None,
                unreachable: other.unreachable,
                exceptional: None,
                skipped: None,
            };
        }
        if other.unreachable {
            return NarrowState {
                narrowed: self.narrowed.clone(),
                not_undefined: self.not_undefined.clone(),
                pending_guard: None,
                pending_preproc: None,
                unreachable: false,
                exceptional: None,
                skipped: None,
            };
        }
        NarrowState {
            narrowed: merge_narrow_maps(&self.narrowed, &other.narrowed),
            not_undefined: intersect_name_sets(&self.not_undefined, &other.not_undefined),
            pending_guard: None,
            pending_preproc: None,
            unreachable: false,
            exceptional: None,
            skipped: None,
        }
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
/// `Unknown`, and an abstract family spelling (`Произвольный`, `ЛюбаяСсылка`, bare
/// `СправочникСсылка`) lowers to `Any` / `AnyRef` / `AnyMetadataRef`; none of them names a
/// single concrete runtime type that `ТипЗнч` can return.
pub(crate) fn checked_type_by_name(db: &dyn TypeKernelDb, name: &str) -> Option<TypeId> {
    let name = name.trim();
    let builtin = bare_name_to_typeid(db, name);
    let id = if builtin != db.unknown() {
        builtin
    } else {
        crate::lower::type_string::lower_constructed_type_name_typeid(db, name)
    };
    (!matches!(
        db.lookup_type(id),
        TypeKind::Unknown
            | TypeKind::Never
            | TypeKind::Any
            | TypeKind::AnyRef
            | TypeKind::AnyMetadataRef { .. }
    ))
    .then_some(id)
}

fn insert_if_informative(state: &mut NarrowState, var: &Name, arms: Box<[TypeId]>) {
    if !arms.is_empty() {
        state.narrowed.insert(fold_name(var), NarrowValue::Narrowed(arms));
    }
}

pub(crate) fn arm_set_from_type_id<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    id: TypeId,
) -> Box<[TypeId]> {
    let arms: Vec<TypeId> = match db.lookup_type(id) {
        TypeKind::Union(members) => members.iter().copied().collect(),
        TypeKind::Unknown | TypeKind::Never | TypeKind::Any => Vec::new(),
        _ => vec![id],
    };
    normalize_arms(db, arms)
}

fn normalize_arms<DB: TypeKernelDb + ?Sized>(db: &DB, arms: Vec<TypeId>) -> Box<[TypeId]> {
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

pub(crate) fn fold_name(n: &Name) -> Name {
    Name::new(intern::NormName::intern(n.as_str()).as_str())
}

/// Whether a check proving `proven` proves the value is exactly `candidate`.
///
/// This is not assignability: `Null` flows into every reference, `Never` into everything, and a
/// metadata reference into anything, none of which a type check proves. A platform object and a
/// refinement of it (a query result carrying its columns, a batch result vs `Массив`), qualified
/// metadata types differing only in object-name casing, and primitives differing only in
/// qualifiers are the same runtime type.
pub(crate) fn is_same_runtime_type<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    candidate: TypeId,
    proven: TypeId,
) -> bool {
    if candidate == proven {
        return true;
    }
    match (db.lookup_type(candidate), db.lookup_type(proven)) {
        (TypeKind::Number(_), TypeKind::Number(_))
        | (TypeKind::String(_), TypeKind::String(_))
        | (TypeKind::Date(_), TypeKind::Date(_)) => return true,
        (TypeKind::MetadataRef(a), TypeKind::MetadataRef(b)) => {
            return a.kind == b.kind && stdx::case::eq_ignore_case(&a.name, &b.name);
        }
        (TypeKind::ThisObject { owner, .. }, TypeKind::MetadataRef(b))
        | (TypeKind::MetadataRef(b), TypeKind::ThisObject { owner, .. }) => {
            return hir_def::ty::MetadataKind::object_kind_for(owner.mdo_type) == Some(b.kind)
                && stdx::case::eq_ignore_case(&owner.name, &b.name);
        }
        (TypeKind::ThisObject { owner: a, .. }, TypeKind::ThisObject { owner: b, .. }) => {
            return a.mdo_type == b.mdo_type && stdx::case::eq_ignore_case(&a.name, &b.name);
        }
        (TypeKind::MetadataObject(a), TypeKind::MetadataObject(b)) => {
            return a.kind == b.kind && stdx::case::eq_ignore_case(&a.name, &b.name);
        }
        (TypeKind::ObjectManager(a), TypeKind::ObjectManager(b)) => {
            return a.mdo == b.mdo && stdx::case::eq_ignore_case(&a.name, &b.name);
        }
        (TypeKind::ThisManager { owner, .. }, TypeKind::ObjectManager(b))
        | (TypeKind::ObjectManager(b), TypeKind::ThisManager { owner, .. }) => {
            return owner.mdo_type == b.mdo && stdx::case::eq_ignore_case(&owner.name, &b.name);
        }
        (TypeKind::ThisManager { owner: a, .. }, TypeKind::ThisManager { owner: b, .. }) => {
            return a.mdo_type == b.mdo_type && stdx::case::eq_ignore_case(&a.name, &b.name);
        }
        (
            TypeKind::MetadataReference { kind: ka, name: na },
            TypeKind::MetadataReference { kind: kb, name: nb },
        ) => {
            return ka == kb && stdx::case::eq_ignore_case(na, nb);
        }
        (
            TypeKind::TabularSection { parent: pa, name: na },
            TypeKind::TabularSection { parent: pb, name: nb },
        )
        | (
            TypeKind::TabularSectionRow { parent: pa, name: na },
            TypeKind::TabularSectionRow { parent: pb, name: nb },
        ) => {
            return pa.kind == pb.kind
                && stdx::case::eq_ignore_case(&pa.name, &pb.name)
                && stdx::case::eq_ignore_case(na, nb);
        }
        _ => {}
    }
    let (Some(own), Some(other)) = (
        crate::method_lookup::platform_type_key_id(db, candidate),
        crate::method_lookup::platform_type_key_id(db, proven),
    ) else {
        return false;
    };
    if stdx::case::eq_ignore_case(&own, &other)
        || crate::platform_type_name::is_same_non_corpus_singleton(&own, &other)
    {
        return true;
    }
    let platform = bsl_platform::PlatformData::instance();
    if let (Some(a), Some(b)) = (platform.get_type(&own), platform.get_type(&other)) {
        return std::ptr::eq(a, b);
    }
    false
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

/// Whether `name` is one of the pure guard built-ins (`ТипЗнч`, `Тип`, `ЗначениеЗаполнено`
/// or their English equivalents).
pub(crate) fn is_guard_builtin_name(name: &Name) -> bool {
    is_value_filled_name(name)
        || is_type_of_name(name)
        || crate::method_lookup::is_platform_name(name, "Тип", "Type")
}

/// Whether `call` is an unshadowed pure guard built-in (`ТипЗнч`, `Тип`, `ЗначениеЗаполнено`)
/// that cannot mutate module variables.
pub(crate) fn is_unshadowed_guard_call(
    body: &Body,
    call: ExprId,
    shadowed_guards: &FxHashSet<Name>,
) -> bool {
    let Expr::Call { callee, .. } = body.expr(call) else {
        return false;
    };
    let Expr::Path(name) = body.expr_idx(*callee) else {
        return false;
    };
    is_guard_builtin_name(name) && !is_guard_callee_shadowed(shadowed_guards, name)
}

/// The type an arm set stands for; the empty set is the unknown type (see [`unknown_arms`]).
pub(crate) fn narrowed_arms_type<DB: TypeKernelDb + ?Sized>(db: &DB, arms: &[TypeId]) -> TypeId {
    if is_unknown_arms(arms) {
        db.unknown()
    } else {
        db.union(arms.to_vec())
    }
}

/// Whether the branch of `guard` that `on_true` names proves the value is not `Неопределено`.
fn guard_excludes_undefined(db: &dyn TypeKernelDb, guard: &Guard, on_true: bool) -> bool {
    match (guard, on_true) {
        (Guard::IsNotUndefined { .. }, true)
        | (Guard::IsUndefined { .. }, false)
        | (Guard::ValueFilled { .. }, true) => true,
        (Guard::NotTypeCheck { type_name, .. }, true)
        | (Guard::TypeCheck { type_name, .. }, false) => {
            checked_type_by_name(db, type_name) == Some(db.undefined())
        }
        _ => false,
    }
}

/// Whether the branch of `guard` that `on_true` names proves the value is `Неопределено`.
fn guard_confirms_undefined(db: &dyn TypeKernelDb, guard: &Guard, on_true: bool) -> bool {
    match (guard, on_true) {
        (Guard::IsUndefined { .. }, true) | (Guard::IsNotUndefined { .. }, false) => true,
        (Guard::TypeCheck { type_name, .. }, true)
        | (Guard::NotTypeCheck { type_name, .. }, false) => {
            checked_type_by_name(db, type_name) == Some(db.undefined())
        }
        _ => false,
    }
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

/// A confirming `ТипЗнч(Х) = Тип("Структура")` / `Тип("Запрос")` narrows to a bare container
/// without keys or query projections; when inference already resolved `base` at this exact read
/// to a literal `Структура` with `structure_keys` fields (soft when conditional, closed when
/// whole-body proven) or a `Запрос` with `query_text_dataflow` projections, keep that projection
/// instead of downgrading it, while leaving `DocComment` parameter types behind after rebinding.
pub(crate) fn prefer_refined_base<DB: TypeKernelDb + ?Sized>(
    db: &DB,
    narrowed: TypeId,
    base: TypeId,
) -> TypeId {
    match (db.lookup_type(narrowed), db.lookup_type(base)) {
        (TypeKind::Structure(nf), TypeKind::Structure(bf))
            if nf.fields.is_none()
                && bf.fields.is_some()
                && bf.origin == Some(bsl_types::kind::TypeOrigin::BslLiteral) =>
        {
            base
        }
        (TypeKind::Query { projections: np }, TypeKind::Query { projections: bp })
            if np.iter().all(Option::is_none) && bp.iter().any(Option::is_some) =>
        {
            base
        }
        _ => narrowed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bsl_types::facet::DateComponent;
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
                s.narrowed.insert(fold_name(&Name::new(n)), NarrowValue::Narrowed(arms));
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
        s.narrowed.insert(fold_name(&Name::new("Х")), NarrowValue::Unknown);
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
        unknown.narrowed.insert(fold_name(&Name::new("Х")), NarrowValue::Unknown);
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
            NarrowValue::Narrowed(arm_set(&db, vec![db.string(None, false), db.undefined()])),
        );
        tr.apply_guard(&mut s, &Guard::ValueFilled { var: Name::new("Х") }, true);
        assert_eq!(overlay_type_id(&db, &s, "Х"), Some(db.string(None, false)));

        // The narrowed set has no witness left: the base must not bring them back.
        let mut s = NarrowState::new();
        s.narrowed.insert(
            fold_name(&Name::new("Х")),
            NarrowValue::Narrowed(arm_set(&db, vec![db.string(None, false)])),
        );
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
            NarrowValue::Narrowed(arm_set(
                &db,
                vec![db.number(None, None), db.string(None, false)],
            )),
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
        s.narrowed.insert(
            fold_name(&Name::new("Х")),
            NarrowValue::Narrowed(arm_set(&db, vec![db.string(None, false)])),
        );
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

    #[test]
    fn copying_after_opaque_reassignment_does_not_inherit_prior_narrowed_type() {
        let mut b = ExprBuilder::new();
        let x1 = b.path("Х");
        let num = b.alloc(Expr::Literal(Literal::Number(1.0.try_into().unwrap())));
        let s1 = b.assign(x1, num);

        let x2 = b.path("Х");
        let ctor = b
            .alloc(Expr::New {
                type_name: Some(Name::new("Структура")), args: Box::new([])
            });
        let s2 = b.assign(x2, ctor);

        let y = b.path("У");
        let x3 = b.path("Х");
        let s3 = b.assign(y, x3);

        let y_read = b.path("У");
        let s4 = b.body.stmts_mut().alloc(Stmt::Expr(y_read));
        b.set_top_level(vec![s1, s2, s3, s4]);

        let db = kdb();
        let mut bases = FxHashMap::default();
        bases.insert(fold_name(&Name::new("Х")), db.number(None, None));
        let result = narrow_own_graph(&db, b.body.clone(), bases).expect("converges");
        assert_eq!(narrowed_type_at(&db, &result, &b.body, y_read, &Name::new("У")), None);
    }

    #[test]
    fn subtracting_after_opaque_reassignment_does_not_resurrect_base_union() {
        let db = kdb();
        let union = db.union(vec![db.number(None, None), db.string(None, false)]);
        let tr = transfer_with_bases(&db, &[("Х", union)]);
        let mut s = NarrowState::new();
        tr.forget_name(&mut s, &Name::new("Х"));
        tr.apply_guard(
            &mut s,
            &Guard::NotTypeCheck { var: Name::new("Х"), type_name: "Число".to_string() },
            true,
        );
        assert_eq!(s.get(&Name::new("Х")), None);
    }

    #[test]
    fn same_runtime_type_folds_metadata_ref_case_and_matches_batch_query_result_with_array() {
        let db = kdb();
        let cfg = bsl_types::testing::RootConfigCtx;
        let upper =
            db.metadata_ref(bsl_types::kind::MetadataKind::CatalogRef, "Номенклатура".into(), &cfg);
        let lower =
            db.metadata_ref(bsl_types::kind::MetadataKind::CatalogRef, "номенклатура".into(), &cfg);
        assert!(is_same_runtime_type(&db, upper, lower));

        let union = db.union(vec![upper, db.string(None, false)]);
        let diff = ty_difference(&db, &arm_set_from_type_id(&db, union), lower);
        assert_eq!(type_id_of_arms(&db, &diff), db.string(None, false));

        let batch = db.intern_type(TypeKind::QueryBatchResult { per_query: Arc::from([None]) });
        let arr = db.array(None);
        assert!(is_same_runtime_type(&db, batch, arr));
        let batch_union = db.union(vec![batch, db.undefined()]);
        let batch_diff = ty_difference(&db, &arm_set_from_type_id(&db, batch_union), arr);
        assert_eq!(type_id_of_arms(&db, &batch_diff), db.undefined());

        assert_eq!(checked_type_by_name(&db, "ЛюбаяСсылка"), None);
    }

    #[test]
    fn straight_line_block_retains_linear_delta_entries() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let mut stmts = Vec::with_capacity(512);
        for i in 0..512 {
            let x = b.path(&format!("Х{i}"));
            let v = b.alloc(Expr::Literal(Literal::Undefined));
            stmts.push(b.assign(x, v));
        }
        b.set_top_level(stmts);
        let result = narrow_own_graph(&db, b.body, FxHashMap::default()).expect("converges");
        assert!(
            result.recorded_statement_states() <= 512,
            "expected linear delta storage, got {}",
            result.recorded_statement_states()
        );
    }

    #[test]
    fn non_converged_loop_does_not_publish_partial_narrowing() {
        let db = kdb();
        let mut b = ExprBuilder::new();
        let x = b.path("Х");
        let one = b.alloc(Expr::Literal(Literal::Bool(true)));
        let init = b.assign(x, one);
        let a = b.path("А");
        let read = b.path("Х");
        let mut loop_body = vec![b.assign(a, read)];
        for _ in 0..3400 {
            let flag = b.path("Ф");
            let t = b.path("Т");
            let v = b.undefined();
            let s = b.assign(t, v);
            loop_body.push(b.if_then(flag, s));
        }
        let x2 = b.path("Х");
        let v2 = b.undefined();
        loop_body.push(b.assign(x2, v2));
        let condition = b.path("Ф");
        let w =
            b.body.stmts_mut().alloc(Stmt::While { condition, body: loop_body.into_boxed_slice() });
        b.set_top_level(vec![init, w]);
        let cfg = Arc::new(
            cfg::CfgBuilder::new().build_graph_from_hir(b.body.body_stmts_typed(), &b.body),
        );
        if let Some(r) = narrow_body(&db, &b.body, cfg, FxHashMap::default()) {
            assert_ne!(
                narrowed_type_at(&db, &r, &b.body, read, &Name::new("Х")),
                Some(db.boolean()),
                "an unconverged solver must not publish the first-iteration type as proven"
            );
        }
    }

    #[test]
    fn straight_line_calls_outside_try_do_not_populate_exceptional_state() {
        let mut b = ExprBuilder::new();
        let mut stmts = Vec::with_capacity(512);
        for i in 0..512 {
            let lhs = b.path(&format!("А{i}"));
            let callee = b.path("Вызов");
            let call = b.call(callee, vec![]);
            stmts.push(b.assign(lhs, call));
        }
        b.set_top_level(stmts);
        let db = kdb();
        let cfg = Arc::new(
            cfg::CfgBuilder::new().build_graph_from_hir(b.body.body_stmts_typed(), &b.body),
        );
        let transfer =
            NarrowingTransfer::new(&db, FxHashMap::default()).with_cfg_metadata(&cfg, &b.body);
        let mut solver = dataflow::DataflowSolver::new(Arc::clone(&cfg), b.body.clone(), transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_initial_state(NarrowState::new());
        let solved = solver.solve().expect("straight-line block must converge");
        for (idx, _) in cfg.vertices() {
            if let Some(st) = solved.block_in(idx) {
                assert!(
                    st.exceptional.is_none(),
                    "block_in({idx:?}) must not track exceptional outside Try"
                );
            }
            if let Some(st) = solved.block_out(idx) {
                assert!(
                    st.exceptional.is_none(),
                    "block_out({idx:?}) must not track exceptional outside Try"
                );
            }
        }
    }

    #[test]
    fn ty_difference_subtracts_this_object_for_matching_metadata_object_type() {
        let db = kdb();
        let obj = db.mk_this_object(
            bsl_types::kind::ConfigId::Root,
            bsl_types::facet::MdoRefFacet::new(
                bsl_metadata::MdoType::Catalog,
                "Номенклатура".to_string(),
            ),
        );
        let checked = checked_type_by_name(&db, "СправочникОбъект.Номенклатура")
            .expect("catalog object type must resolve");
        let n = db.number(None, None);
        assert_eq!(ty_difference(&db, &[obj, n], checked).as_ref(), &[n]);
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

    #[test]
    fn not_undefined_tracks_all_four_guards_and_confirms_clears_existing_fact() {
        let db = InMemoryDb::new();
        let transfer = NarrowingTransfer::new(&db, FxHashMap::default());
        let var = Name::new("Х");
        let folded = fold_name(&var);
        let cases = [
            (Guard::IsNotUndefined { var: var.clone() }, true),
            (Guard::IsUndefined { var: var.clone() }, false),
            (
                Guard::NotTypeCheck {
                    var: var.clone(), type_name: "Неопределено".to_owned()
                },
                true,
            ),
            (
                Guard::TypeCheck {
                    var: var.clone(), type_name: "Неопределено".to_owned()
                },
                false,
            ),
        ];
        for (guard, excludes_on_true) in cases {
            let mut state = NarrowState::new();
            transfer.apply_guard(&mut state, &guard, excludes_on_true);
            assert!(
                state.not_undefined.contains(&folded),
                "excluding branch of {guard:?} must insert not_undefined"
            );
            // Confirming branch must remove an already established `{x}` -> empty.
            transfer.apply_guard(&mut state, &guard, !excludes_on_true);
            assert!(
                !state.not_undefined.contains(&folded),
                "confirming branch of {guard:?} must clear existing not_undefined"
            );
        }

        // `ЗначениеЗаполнено(Х)` proves `Х <> Неопределено` on its true branch, and its false
        // branch does not prove `Х = Неопределено` (empty string/zero/empty collection).
        let value_filled = Guard::ValueFilled { var };
        let mut vf_state = NarrowState::new();
        transfer.apply_guard(&mut vf_state, &value_filled, true);
        assert!(vf_state.not_undefined.contains(&folded));
        transfer.apply_guard(&mut vf_state, &value_filled, false);
        assert!(vf_state.not_undefined.contains(&folded));
    }

    #[test]
    fn not_undefined_join_intersects_branches_and_is_associative() {
        let x = fold_name(&Name::new("Х"));
        let y = fold_name(&Name::new("У"));

        let mut a = NarrowState::new();
        a.not_undefined.insert(x.clone());
        a.not_undefined.insert(y.clone());

        let mut b = NarrowState::new();
        b.not_undefined.insert(x.clone());

        let c = NarrowState::new();
        let bottom = NarrowState::unreachable_bottom();

        assert_eq!(a.join(&b).not_undefined, FxHashSet::from_iter([x.clone()]));
        assert!(a.join(&c).not_undefined.is_empty());
        assert_eq!(bottom.join(&a).not_undefined, a.not_undefined);
        assert_eq!(a.join(&bottom).not_undefined, a.not_undefined);
        assert_eq!(a.join(&b).join(&c), a.join(&b.join(&c)));
    }

    #[test]
    fn not_undefined_killed_on_same_opaque_overwrite_and_execute() {
        let db = InMemoryDb::new();
        let mut body = Body::new();
        let x_target = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let call_callee = body.exprs_mut().alloc(Expr::Path(Name::new("Получить")));
        let call_rhs =
            body.exprs_mut().alloc(Expr::Call { callee: call_callee, args: Box::new([]) });
        let assign_stmt =
            body.stmts_mut().alloc(Stmt::Assign { target: x_target, value: call_rhs });
        let exec_arg = body.exprs_mut().alloc(Expr::Literal(Literal::String("Х = 1".to_owned())));
        let exec_stmt = body.stmts_mut().alloc(Stmt::Execute { expr: exec_arg });

        let mut expr_types = FxHashMap::default();
        expr_types.insert(ExprId::from_idx(call_rhs), db.undefined());
        let transfer =
            NarrowingTransfer::new(&db, FxHashMap::default()).with_expr_types(&expr_types);

        let folded = fold_name(&Name::new("Х"));
        let mut state = NarrowState::new();
        state
            .narrowed
            .insert(folded.clone(), NarrowValue::Opaque(arm_set_from_type_id(&db, db.undefined())));
        state.not_undefined.insert(folded.clone());

        // Overwriting `Х` with another `Opaque([Неопределено])` leaves `state.narrowed` equal,
        // yet MUST unconditionally kill `not_undefined` and notify the kill callback.
        let mut killed = Vec::new();
        transfer.apply_stmt_in_place(
            assign_stmt,
            &mut state,
            &body,
            false,
            &mut |_, _| {},
            &mut |k| killed.push(k.clone()),
        );
        assert!(!state.not_undefined.contains(&folded));
        assert_eq!(killed, vec![folded.clone()]);

        // `Выполнить` clears all `not_undefined` entries even without `call_rebound`.
        state.not_undefined.insert(folded.clone());
        let mut exec_killed = Vec::new();
        transfer.apply_stmt_in_place(
            exec_stmt,
            &mut state,
            &body,
            false,
            &mut |_, _| {},
            &mut |k| exec_killed.push(k.clone()),
        );
        assert!(state.not_undefined.is_empty());
        assert_eq!(exec_killed, vec![folded]);
    }

    #[test]
    fn not_undefined_preserved_on_try_exception_and_foreach_skipped_edges() {
        let db = InMemoryDb::new();
        let mut body = Body::new();
        let elem_var = body.bindings_mut().alloc(hir_def::hir::Binding::var(Name::new("Х")));
        let coll = body.exprs_mut().alloc(Expr::Path(Name::new("Список")));
        let loop_stmt = body.stmts_mut().alloc(Stmt::ForEach {
            var: elem_var,
            collection: coll,
            body: Box::new([]),
        });
        body.set_body_stmts(Box::new([loop_stmt]));

        let cfg =
            Arc::new(cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), &body));
        let transfer =
            NarrowingTransfer::new(&db, FxHashMap::default()).with_cfg_metadata(&cfg, &body);

        let folded = fold_name(&Name::new("Х"));
        let mut state = NarrowState::new();
        state.not_undefined.insert(folded.clone());
        transfer.transfer_loop_var_bind(hir_def::BindingId::from_idx(elem_var), &mut state, &body);
        assert!(
            !state.not_undefined.contains(&folded),
            "binding the loop variable must kill not_undefined on the body path"
        );
        let skipped_exit = transfer.transfer_edge(CfgEdgeType::FalseBranch, &state);
        assert!(
            skipped_exit.not_undefined.contains(&folded),
            "empty ForEach exit (skipped snapshot) must preserve prior not_undefined"
        );

        let mut exc_state = NarrowState::new();
        exc_state.exceptional = Some(VarSnapshot {
            narrowed: FxHashMap::default(),
            not_undefined: FxHashSet::from_iter([folded.clone()]),
        });
        let exc_exit = transfer.transfer_edge(CfgEdgeType::Exception, &exc_state);
        assert!(exc_exit.not_undefined.contains(&folded));
    }

    fn solve_with_initial(
        cfg: &Arc<cfg::ControlFlowGraph>,
        body: &Body,
        transfer: NarrowingTransfer<'_>,
        initial: NarrowState,
    ) -> NarrowSolution {
        let fold_transfer = transfer.clone();
        let mut solver = dataflow::DataflowSolver::new(Arc::clone(cfg), body.clone(), transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_initial_state(initial);
        let df = solver.solve().filter(|r| r.converged()).expect("converged");
        let expr_index = NarrowExprIndex::build(body, df.cfg());
        NarrowSolution::new(
            &fold_transfer,
            body,
            df,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            expr_index,
        )
    }

    #[test]
    fn not_undefined_block_kills_merge_for_both_reachable_and_one_sided_join_with() {
        let db = InMemoryDb::new();
        let mut body = Body::new();
        let x_target = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let call_callee = body.exprs_mut().alloc(Expr::Path(Name::new("Получить")));
        let call_rhs =
            body.exprs_mut().alloc(Expr::Call { callee: call_callee, args: Box::new([]) });
        let stmt0 = body.stmts_mut().alloc(Stmt::Assign { target: x_target, value: call_rhs });
        let read_x = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let y_target = body.exprs_mut().alloc(Expr::Path(Name::new("У")));
        let stmt1 = body.stmts_mut().alloc(Stmt::Assign { target: y_target, value: read_x });
        body.set_body_stmts(Box::new([stmt0, stmt1]));

        let cfg =
            Arc::new(cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), &body));
        let bb_node = cfg
            .vertices()
            .find_map(|(idx, v)| matches!(v, cfg::CfgVertex::BasicBlock(_)).then_some(idx))
            .expect("basic block");

        let mut expr_types = FxHashMap::default();
        expr_types.insert(ExprId::from_idx(call_rhs), db.undefined());
        let transfer =
            NarrowingTransfer::new(&db, FxHashMap::default()).with_expr_types(&expr_types);

        let name = Name::new("Х");
        let folded = fold_name(&name);
        let mut reachable_in = NarrowState::new();
        reachable_in
            .narrowed
            .insert(folded.clone(), NarrowValue::Opaque(arm_set_from_type_id(&db, db.undefined())));
        reachable_in.not_undefined.insert(folded.clone());

        // Case 1: one-sided `(None, Some(_))` join where `a` has unreachable `bb_node` and `b`
        // enters with `not_undefined = {Х}` and kills it at pos 0 (`stmt0`) without changing `Opaque`.
        let mut a_sol =
            solve_with_initial(&cfg, &body, transfer.clone(), NarrowState::unreachable_bottom());
        let b_sol = solve_with_initial(&cfg, &body, transfer, reachable_in.clone());
        assert!(b_sol.is_not_undefined_at(bb_node, Some(stmt0), call_rhs, &name));
        assert!(!b_sol.is_not_undefined_at(bb_node, Some(stmt1), read_x, &name));

        a_sol.join_with(b_sol.clone());
        assert!(a_sol.is_not_undefined_at(bb_node, Some(stmt0), call_rhs, &name));
        assert!(
            !a_sol.is_not_undefined_at(bb_node, Some(stmt1), read_x, &name),
            "one-sided (None, Some(_)) join_with must preserve block_not_undefined_kills"
        );

        // Case 2: both-reachable join where left kills at pos 1 and right kills at pos 0 -> min(1, 0) = 0.
        let mut left_sol = solve_with_initial(
            &cfg,
            &body,
            NarrowingTransfer::new(&db, FxHashMap::default()),
            reachable_in,
        );
        left_sol.block_not_undefined_kills.insert(bb_node, FxHashMap::from_iter([(folded, 1u32)]));
        left_sol.join_with(b_sol);
        assert!(left_sol.is_not_undefined_at(bb_node, Some(stmt0), call_rhs, &name));
        assert!(!left_sol.is_not_undefined_at(bb_node, Some(stmt1), read_x, &name));
    }

    #[test]
    fn not_undefined_loop_entry_multi_root_kills_upper_bound_directly_and_after_join_with() {
        let db = InMemoryDb::new();
        let mut body = Body::new();
        let loop_var = body.bindings_mut().alloc(hir_def::hir::Binding::var(Name::new("И")));
        let reset_fn = body.exprs_mut().alloc(Expr::Path(Name::new("Сбросить")));
        let lower_arg = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let lower =
            body.exprs_mut().alloc(Expr::Call { callee: reset_fn, args: Box::new([lower_arg]) });
        let bound_fn = body.exprs_mut().alloc(Expr::Path(Name::new("Граница")));
        let upper_arg = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let upper =
            body.exprs_mut().alloc(Expr::Call { callee: bound_fn, args: Box::new([upper_arg]) });
        let for_stmt = body.stmts_mut().alloc(Stmt::For {
            var: loop_var,
            from: lower,
            to: upper,
            body: Box::new([]),
        });
        body.set_body_stmts(Box::new([for_stmt]));

        let cfg =
            Arc::new(cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), &body));
        let loop_node = cfg
            .vertices()
            .find_map(|(idx, v)| {
                matches!(v, cfg::CfgVertex::LoopEntry(entry) if entry.roots().len() > 1)
                    .then_some(idx)
            })
            .expect("multi-root LoopEntry vertex");

        let name = Name::new("Х");
        let folded = fold_name(&name);
        let mut rebound = CallRebound::default();
        rebound.headers.insert(lower, Box::new([folded.clone()]));
        let transfer_killing =
            NarrowingTransfer::new(&db, FxHashMap::default()).with_call_rebound(rebound);
        let transfer_clean = NarrowingTransfer::new(&db, FxHashMap::default());

        let mut reachable_in = NarrowState::new();
        reachable_in.not_undefined.insert(folded);

        let b_sol = solve_with_initial(&cfg, &body, transfer_killing, reachable_in.clone());
        // Explicit check on LoopEntry: lower still sees not_undefined, upper sees it killed.
        assert!(b_sol.is_not_undefined_at(loop_node, None, lower, &name));
        assert!(!b_sol.is_not_undefined_at(loop_node, None, upper, &name));

        // One-sided `(None, Some(_))` join_with must preserve header_not_undefined_kills.
        let mut a_unreach = solve_with_initial(
            &cfg,
            &body,
            transfer_clean.clone(),
            NarrowState::unreachable_bottom(),
        );
        a_unreach.join_with(b_sol.clone());
        assert!(a_unreach.is_not_undefined_at(loop_node, None, lower, &name));
        assert!(!a_unreach.is_not_undefined_at(loop_node, None, upper, &name));

        // Both-reachable join_with where only the right class kills lower -> upper is killed.
        let mut a_clean = solve_with_initial(&cfg, &body, transfer_clean, reachable_in);
        assert!(a_clean.is_not_undefined_at(loop_node, None, upper, &name));
        a_clean.join_with(b_sol);
        assert!(a_clean.is_not_undefined_at(loop_node, None, lower, &name));
        assert!(!a_clean.is_not_undefined_at(loop_node, None, upper, &name));
    }

    #[test]
    fn is_undefined_guard_exhausted_checks_flow_value_variants() {
        let db = InMemoryDb::new();
        let mut body = Body::new();
        let read_x = body.exprs_mut().alloc(Expr::Path(Name::new("Х")));
        let y_target = body.exprs_mut().alloc(Expr::Path(Name::new("У")));
        let stmt = body.stmts_mut().alloc(Stmt::Assign { target: y_target, value: read_x });
        body.set_body_stmts(Box::new([stmt]));

        let cfg =
            Arc::new(cfg::CfgBuilder::new().build_graph_from_hir(body.body_stmts_typed(), &body));
        let name = Name::new("Х");
        let folded = fold_name(&name);
        let index = NarrowExprIndex::build(&body, &cfg);

        let check = |flow_val: Option<NarrowValue>| -> bool {
            let mut state = NarrowState::new();
            state.not_undefined.insert(folded.clone());
            if let Some(v) = flow_val {
                state.narrowed.insert(folded.clone(), v);
            }
            let sol = solve_with_initial(
                &cfg,
                &body,
                NarrowingTransfer::new(&db, FxHashMap::default()),
                state,
            );
            index.is_undefined_guard_exhausted(&db, &sol, &body, read_x, &name, db.undefined())
        };

        assert!(check(Some(NarrowValue::Opaque(arm_set_from_type_id(&db, db.undefined())))));
        assert!(check(Some(NarrowValue::Base(arm_set_from_type_id(&db, db.undefined())))));
        assert!(!check(Some(NarrowValue::Opaque(Box::new([])))));
        assert!(!check(Some(NarrowValue::Opaque(arm_set_from_type_id(
            &db,
            db.number(None, None)
        )))));
        assert!(!check(Some(NarrowValue::Narrowed(arm_set_from_type_id(&db, db.undefined())))));
        assert!(!check(Some(NarrowValue::Unknown)));
        assert!(!check(None));
    }

    #[test]
    fn promise_russian_and_english_are_same_runtime_type() {
        let db = InMemoryDb::new();
        let ru = checked_type_by_name(&db, "Обещание").expect("Обещание must resolve");
        let en = checked_type_by_name(&db, "Promise").expect("Promise must resolve");
        assert!(is_same_runtime_type(&db, ru, en));
        assert!(is_same_runtime_type(&db, en, ru));
    }
}
