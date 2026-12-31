use cfg::CfgEdgeType;
use dataflow::{Lattice, Transfer};
use hir_def::body::events::{for_each_expr_child, for_each_stmt_expr_root};
use hir_def::body::Body;
use hir_def::hir::{BinaryOp, Expr, Literal, Stmt};
use hir_def::{DefWithBodyId, ExprId, IdConversion, MethodIdInput, ModuleId, Name};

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

fn join_narrow_values(a: Option<&NarrowValue>, b: Option<&NarrowValue>) -> Option<NarrowValue> {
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

/// Who answered a request for the arms a variable carries.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArmSource {
    /// The dataflow state: a narrowed or unknown type at this point, authoritative.
    Flow,
    /// An opaque write at this point whose RHS type is known from inference.
    Opaque,
    /// The flow-insensitive first read of the name; it may describe another value.
    Bootstrap,
}

type PreprocKey = (cfg_types::LocalRange, Option<cfg_types::LocalRange>);

#[derive(Clone)]
pub(crate) struct NarrowingTransfer<'db> {
    db: &'db dyn TypeKernelDb,
    base_types: FxHashMap<Name, TypeId>,
    /// Expression types from inference for RHS of opaque assignments (`Новый`, calls, etc.).
    expr_types: Option<&'db FxHashMap<ExprId, TypeId>>,
    /// Assignment targets the platform refuses to rebind (unwritable global-context properties
    /// and read-only form-self properties).
    rejected_targets: FxHashSet<ExprIdx>,
    /// Assignment targets resolved to writable form-self properties: writing them invalidates
    /// prior narrowing without substituting the property's type with the RHS.
    form_member_targets: FxHashSet<ExprIdx>,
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
    /// Statements in preprocessor branches no environment compiles: their writes never run.
    dead_stmts: FxHashSet<StmtIdx>,
    /// Header expressions belonging to statements in `dead_stmts`.
    dead_headers: FxHashSet<ExprIdx>,
    /// Loop variable bindings belonging to loops in `dead_stmts`.
    dead_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Loop variable bindings belonging to `Для Каждого` loops (their `FalseBranch` exit does
    /// not overwrite the loop variable).
    for_each_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Statements/headers/loop-vars whose CFG vertex actually has an outgoing `Exception` edge:
    /// outside protected `Попытка` regions `state.exceptional` is never built.
    exception_stmts: FxHashSet<StmtIdx>,
    exception_headers: FxHashSet<ExprIdx>,
    exception_loop_vars: FxHashSet<hir_def::BindingId>,
    /// Current-module `Перем` declarations referenced in the body.
    own_module_vars: FxHashSet<intern::NormName>,
    /// By-reference parameters (`!is_val`) of the body, folded. Two by-ref parameters (or a
    /// by-ref parameter and a module variable) may alias the same storage cell at the caller.
    by_ref_params: FxHashSet<Name>,
    /// Module-level and application-module exported `Перем` variables invalidated by any
    /// mutating call or `Выполнить` (filtered per compilation-environment class).
    call_mutable_module_vars: Vec<Name>,
    /// Statements containing a non-constructor, non-guard call or `Выполнить` that invalidates
    /// narrowed module variables.
    module_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a non-constructor, non-guard call that invalidates narrowed
    /// module variables.
    module_mutating_headers: FxHashSet<ExprIdx>,
    /// Statements containing `Выполнить` or a call that may mutate module/caller state (excludes
    /// constructors, unshadowed guard built-ins, and pure state-free platform globals).
    not_undefined_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a call that may mutate module/caller state.
    not_undefined_mutating_headers: FxHashSet<ExprIdx>,
    /// Per-`PreprocCondition` branch truth values for the active environment equivalence class.
    preproc_decisions: FxHashMap<PreprocKey, Option<bool>>,
    /// Whether to fall back to syntactic `*.Свойство(k, out)` invalidation (used only by
    /// standalone `narrow_body` when `call_rebound` from inference is unavailable).
    syntactic_property_outputs: bool,
}

impl<'db> NarrowingTransfer<'db> {
    pub(crate) fn new(db: &'db dyn TypeKernelDb, base_types: FxHashMap<Name, TypeId>) -> Self {
        Self {
            db,
            base_types,
            expr_types: None,
            rejected_targets: FxHashSet::default(),
            form_member_targets: FxHashSet::default(),
            call_rebound: FxHashMap::default(),
            header_rebound: FxHashMap::default(),
            shadowed_guard_callees: FxHashSet::default(),
            dead_stmts: FxHashSet::default(),
            dead_headers: FxHashSet::default(),
            dead_loop_vars: FxHashSet::default(),
            for_each_loop_vars: FxHashSet::default(),
            exception_stmts: FxHashSet::default(),
            exception_headers: FxHashSet::default(),
            exception_loop_vars: FxHashSet::default(),
            own_module_vars: FxHashSet::default(),
            by_ref_params: FxHashSet::default(),
            call_mutable_module_vars: Vec::new(),
            module_mutating_stmts: FxHashSet::default(),
            module_mutating_headers: FxHashSet::default(),
            not_undefined_mutating_stmts: FxHashSet::default(),
            not_undefined_mutating_headers: FxHashSet::default(),
            preproc_decisions: FxHashMap::default(),
            syntactic_property_outputs: true,
        }
    }

    fn with_cfg_metadata(mut self, cfg: &cfg::ControlFlowGraph, body: &Body) -> Self {
        for param_id in body.params() {
            let binding = body.binding(param_id);
            if !binding.is_val {
                self.by_ref_params.insert(fold_name(&binding.name));
            }
        }
        for (_, stmt) in body.stmts_iter() {
            if let Stmt::ForEach { var, .. } = stmt {
                self.for_each_loop_vars.insert(hir_def::BindingId::from_idx(*var));
            }
        }
        for (node, vertex) in cfg.vertices() {
            let has_exception =
                cfg.outgoing_edges(node).any(|(_, edge)| *edge == CfgEdgeType::Exception);
            if !has_exception {
                continue;
            }
            match vertex {
                cfg::CfgVertex::BasicBlock(bb) => {
                    for &stmt_id in bb.statements() {
                        self.exception_stmts.insert(stmt_id.to_idx());
                    }
                }
                cfg::CfgVertex::Conditional(v) => {
                    self.exception_headers.insert(v.condition.to_idx());
                }
                cfg::CfgVertex::WhileHeader(v) => {
                    self.exception_headers.insert(v.condition.to_idx());
                }
                cfg::CfgVertex::LoopEntry(v) => {
                    for &root in v.roots() {
                        self.exception_headers.insert(root.to_idx());
                    }
                }
                cfg::CfgVertex::ForHeader(v) => {
                    self.exception_loop_vars.insert(v.loop_var);
                }
                cfg::CfgVertex::ForEachHeader(v) => {
                    self.exception_loop_vars.insert(v.loop_var);
                }
                _ => {}
            }
        }
        self
    }

    fn with_expr_types(mut self, expr_types: &'db FxHashMap<ExprId, TypeId>) -> Self {
        self.expr_types = Some(expr_types);
        self
    }

    fn with_shadowed_guard_callees(mut self, shadowed: FxHashSet<Name>) -> Self {
        self.shadowed_guard_callees = shadowed;
        self
    }

    fn with_shared_module_vars(mut self, shared: crate::infer::SharedModuleVars) -> Self {
        self.own_module_vars = shared.own_by_norm;
        self.call_mutable_module_vars = shared.call_mutable.into_iter().collect();
        self
    }

    fn with_preproc_decisions(
        mut self,
        decisions: FxHashMap<PreprocKey, Option<bool>>,
        class_locals: &FxHashSet<intern::NormName>,
    ) -> Self {
        if !class_locals.is_empty() {
            self.own_module_vars.retain(|norm| !class_locals.contains(norm));
            self.call_mutable_module_vars
                .retain(|name| !class_locals.contains(&intern::NormName::intern(name.as_str())));
        }
        self.preproc_decisions = decisions;
        self
    }

    fn with_call_rebound(mut self, call_rebound: CallRebound) -> Self {
        self.call_rebound = call_rebound.stmts;
        self.header_rebound = call_rebound.headers;
        self.module_mutating_stmts = call_rebound.module_mutating_stmts;
        self.module_mutating_headers = call_rebound.module_mutating_headers;
        self.not_undefined_mutating_stmts = call_rebound.not_undefined_mutating_stmts;
        self.not_undefined_mutating_headers = call_rebound.not_undefined_mutating_headers;
        self.syntactic_property_outputs = false;
        self
    }

    fn with_dead_stmts(mut self, dead_stmts: FxHashSet<StmtIdx>, body: &Body) -> Self {
        let mut dead_headers = FxHashSet::default();
        let mut dead_loop_vars = FxHashSet::default();
        for &stmt_idx in &dead_stmts {
            match body.stmt_idx(stmt_idx) {
                Stmt::If(if_stmt) => {
                    dead_headers.insert(if_stmt.condition);
                    for (cond, _) in if_stmt.elsif_branches.iter() {
                        dead_headers.insert(*cond);
                    }
                }
                Stmt::While { condition, .. } => {
                    dead_headers.insert(*condition);
                }
                Stmt::For { var, from, to, .. } => {
                    dead_headers.insert(*from);
                    dead_headers.insert(*to);
                    dead_loop_vars.insert(hir_def::BindingId::from_idx(*var));
                }
                Stmt::ForEach { var, collection, .. } => {
                    dead_headers.insert(*collection);
                    dead_loop_vars.insert(hir_def::BindingId::from_idx(*var));
                }
                _ => {}
            }
        }
        self.dead_stmts = dead_stmts;
        self.dead_headers = dead_headers;
        self.dead_loop_vars = dead_loop_vars;
        self
    }

    fn with_rejected_targets(mut self, rejected_targets: FxHashSet<ExprIdx>) -> Self {
        self.rejected_targets = rejected_targets;
        self
    }

    fn with_form_member_targets(mut self, form_member_targets: FxHashSet<ExprIdx>) -> Self {
        self.form_member_targets = form_member_targets;
        self
    }

    fn kill_not_undefined_and_aliases(
        &self,
        state: &mut NarrowState,
        folded: &Name,
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        if state.not_undefined.remove(folded) {
            on_kill_not_undefined(folded);
        }
        if state.not_undefined.is_empty() {
            return;
        }
        let is_by_ref = self.by_ref_params.contains(folded);
        let is_own_module =
            self.own_module_vars.contains(&intern::NormName::intern(folded.as_str()));
        if !is_by_ref && !is_own_module {
            return;
        }
        for alias in &self.by_ref_params {
            if state.not_undefined.remove(alias) {
                on_kill_not_undefined(alias);
            }
        }
        if is_by_ref {
            for &var_norm in &self.own_module_vars {
                let mod_name = Name::new(var_norm.as_str());
                if state.not_undefined.remove(&mod_name) {
                    on_kill_not_undefined(&mod_name);
                }
            }
        }
    }

    fn forget_folded(&self, state: &mut NarrowState, folded: Name) {
        self.kill_not_undefined_and_aliases(state, &folded, &mut |_| {});
        state.narrowed.insert(folded, NarrowValue::Opaque(Box::new([])));
    }

    fn forget_name(&self, state: &mut NarrowState, name: &Name) {
        self.forget_folded(state, fold_name(name));
    }

    fn forget_property_outputs(&self, body: &Body, expr: ExprIdx, state: &mut NarrowState) {
        for_each_expr_child(body, expr, &mut |child| {
            self.forget_property_outputs(body, child, state);
        });
        if let Some((_, output, _)) = crate::structure_keys::property_out_arg(body, expr) {
            self.forget_name(state, output);
        }
    }

    fn apply_guard(&self, state: &mut NarrowState, guard: &Guard, on_true: bool) {
        if guard_excludes_undefined(self.db, guard, on_true) {
            state.not_undefined.insert(fold_name(guard_var(guard)));
        } else if guard_confirms_undefined(self.db, guard, on_true) {
            state.not_undefined.remove(&fold_name(guard_var(guard)));
        }
        match guard {
            Guard::TypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, on_true);
            }
            Guard::NotTypeCheck { var, type_name } => {
                self.apply_type_check(state, var, type_name, !on_true);
            }
            Guard::IsUndefined { var } => {
                if on_true {
                    insert_if_informative(
                        state,
                        var,
                        arm_set_from_type_id(self.db, self.db.undefined()),
                    );
                } else if let Some(val) = self.complement_of(state, var, self.db.undefined()) {
                    state.narrowed.insert(fold_name(var), val);
                }
            }
            Guard::IsNotUndefined { var } => {
                if on_true {
                    if let Some(val) = self.complement_of(state, var, self.db.undefined()) {
                        state.narrowed.insert(fold_name(var), val);
                    }
                } else {
                    insert_if_informative(
                        state,
                        var,
                        arm_set_from_type_id(self.db, self.db.undefined()),
                    );
                }
            }
            Guard::ValueFilled { var } => {
                if on_true {
                    let Some((current, _)) = self.current_arms(state, var) else {
                        return;
                    };
                    if is_unknown_arms(&current) {
                        return;
                    }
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
                state.narrowed.insert(fold_name(var), NarrowValue::Unknown);
            }
            return;
        };
        if holds {
            let confirmed = self
                .current_arms(state, var)
                .map(|(current, _)| confirmed_arms(self.db, &current, matched))
                .unwrap_or_default();
            let arms = if confirmed.is_empty() {
                arm_set_from_type_id(self.db, matched)
            } else {
                confirmed
            };
            insert_if_informative(state, var, arms);
        } else if let Some(val) = self.complement_of(state, var, matched) {
            state.narrowed.insert(fold_name(var), val);
        }
    }

    /// The type `var` carries at this point, with the source that answered: the flow-sensitive
    /// arm set when the state holds one, an opaque write's own RHS arms when known, and the
    /// first-read base only when the variable has not been overwritten on this path.
    fn current_arms(&self, state: &NarrowState, var: &Name) -> Option<(Box<[TypeId]>, ArmSource)> {
        let folded = fold_name(var);
        match state.narrowed.get(&folded) {
            Some(NarrowValue::Narrowed(arms)) => Some((arms.clone(), ArmSource::Flow)),
            Some(NarrowValue::Unknown) => Some((unknown_arms(), ArmSource::Flow)),
            Some(NarrowValue::Base(arms)) => Some((arms.clone(), ArmSource::Bootstrap)),
            Some(NarrowValue::Opaque(arms)) => {
                (!arms.is_empty()).then(|| (arms.clone(), ArmSource::Opaque))
            }
            None => {
                let &base = self.base_types.get(&folded)?;
                Some((arm_set_from_type_id(self.db, base), ArmSource::Bootstrap))
            }
        }
    }

    /// What is left of `var` once `matched` is excluded.
    ///
    /// A flow-sensitive narrowed set that does not carry `matched` stays as it is. A bootstrap
    /// or opaque set that does not carry it proves nothing new, so the answer is `None`.
    fn complement_of(
        &self,
        state: &NarrowState,
        var: &Name,
        matched: TypeId,
    ) -> Option<NarrowValue> {
        let (arms, source) = self.current_arms(state, var)?;
        if is_unknown_arms(&arms) {
            return Some(NarrowValue::Unknown);
        }
        let carries_matched = arms.iter().any(|arm| is_same_runtime_type(self.db, *arm, matched));
        if source != ArmSource::Flow && !carries_matched {
            return None;
        }
        let remaining = ty_difference(self.db, &arms, matched);
        (!remaining.is_empty()).then_some(NarrowValue::Narrowed(remaining))
    }

    fn infer_rhs_value(&self, value: ExprIdx, state: &NarrowState, body: &Body) -> NarrowValue {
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
                NarrowValue::Narrowed(arm_set_from_type_id(self.db, id))
            }
            Expr::Path(name) => {
                let folded = fold_name(name);
                let val = if let Some(val) = state.narrowed.get(&folded) {
                    match val {
                        NarrowValue::Base(arms) => NarrowValue::Narrowed(arms.clone()),
                        other => other.clone(),
                    }
                } else if let Some(&base) = self.base_types.get(&folded) {
                    let arms = arm_set_from_type_id(self.db, base);
                    if arms.is_empty() {
                        NarrowValue::Opaque(Box::new([]))
                    } else {
                        NarrowValue::Narrowed(arms)
                    }
                } else {
                    NarrowValue::Opaque(Box::new([]))
                };
                if body.is_await_expression(value) {
                    self.unwrap_awaited_narrow_value(val)
                } else {
                    val
                }
            }
            _ => {
                let arms = self
                    .expr_types
                    .and_then(|map| map.get(&ExprId::from_idx(value)).copied())
                    .map(|tid| arm_set_from_type_id(self.db, tid))
                    .unwrap_or_default();
                NarrowValue::Opaque(arms)
            }
        }
    }
    fn unwrap_awaited_narrow_value(&self, val: NarrowValue) -> NarrowValue {
        let has_promise = |arms: &[TypeId]| {
            arms.iter()
                .any(|&arm| crate::platform_type_name::unwrap_awaited_promise(self.db, arm) != arm)
        };
        match val {
            NarrowValue::Narrowed(arms) if has_promise(&arms) => {
                NarrowValue::Narrowed(unknown_arms())
            }
            NarrowValue::Opaque(arms) if has_promise(&arms) => NarrowValue::Opaque(unknown_arms()),
            other => other,
        }
    }

    fn set_and_notify(
        &self,
        state: &mut NarrowState,
        folded: Name,
        val: NarrowValue,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        self.kill_not_undefined_and_aliases(state, &folded, on_kill_not_undefined);
        if state.narrowed.get(&folded) != Some(&val) {
            on_change(&folded, &val);
            state.narrowed.insert(folded, val);
        }
    }

    fn forget_property_outputs_notify(
        &self,
        body: &Body,
        expr: ExprIdx,
        state: &mut NarrowState,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        for_each_expr_child(body, expr, &mut |child| {
            self.forget_property_outputs_notify(
                body,
                child,
                state,
                on_change,
                on_kill_not_undefined,
            );
        });
        if let Some((_, output, _)) = crate::structure_keys::property_out_arg(body, expr) {
            self.set_and_notify(
                state,
                fold_name(output),
                NarrowValue::Opaque(Box::new([])),
                on_change,
                on_kill_not_undefined,
            );
        }
    }

    /// Applies one statement to `state` in place, reporting each variable whose entry changed.
    fn apply_stmt_in_place(
        &self,
        stmt_idx: StmtIdx,
        state: &mut NarrowState,
        body: &Body,
        track_exceptional: bool,
        on_change: &mut impl FnMut(&Name, &NarrowValue),
        on_kill_not_undefined: &mut impl FnMut(&Name),
    ) {
        if self.dead_stmts.contains(&stmt_idx) {
            *state = NarrowState::unreachable_bottom();
            return;
        }
        if self.syntactic_property_outputs {
            for_each_stmt_expr_root(body, stmt_idx, &mut |expr| {
                self.forget_property_outputs_notify(
                    body,
                    expr,
                    state,
                    on_change,
                    on_kill_not_undefined,
                );
            });
        }
        if let Some(names) = self.call_rebound.get(&stmt_idx) {
            for name in names.iter() {
                self.set_and_notify(
                    state,
                    name.clone(),
                    NarrowValue::Opaque(Box::new([])),
                    on_change,
                    on_kill_not_undefined,
                );
            }
        }
        if matches!(body.stmt_idx(stmt_idx), Stmt::Execute { .. }) {
            for folded in state.not_undefined.drain() {
                on_kill_not_undefined(&folded);
            }
        }
        if !self.call_mutable_module_vars.is_empty()
            && self.module_mutating_stmts.contains(&stmt_idx)
        {
            let opaque = NarrowValue::Opaque(Box::new([]));
            for name in &self.call_mutable_module_vars {
                if state.narrowed.get(name) != Some(&opaque) {
                    on_change(name, &opaque);
                    state.narrowed.insert(name.clone(), opaque.clone());
                }
            }
        }
        if (!self.call_mutable_module_vars.is_empty() || !self.by_ref_params.is_empty())
            && self.not_undefined_mutating_stmts.contains(&stmt_idx)
        {
            for name in &self.call_mutable_module_vars {
                if state.not_undefined.remove(name) {
                    on_kill_not_undefined(name);
                }
            }
            for param in &self.by_ref_params {
                if state.not_undefined.remove(param) {
                    on_kill_not_undefined(param);
                }
            }
        }
        if track_exceptional
            && self.exception_stmts.contains(&stmt_idx)
            && !dataflow::is_non_raising_assignment(body, stmt_idx)
        {
            state.exceptional = Some(match &state.exceptional {
                Some(prev) => merge_snapshots(prev, &state.narrowed, &state.not_undefined),
                None => VarSnapshot {
                    narrowed: state.narrowed.clone(),
                    not_undefined: state.not_undefined.clone(),
                },
            });
        }
        if let Stmt::Assign { target, value } = body.stmt_idx(stmt_idx) {
            match body.expr_idx(*target) {
                Expr::Path(name) => {
                    if self.rejected_targets.contains(target) {
                        return;
                    }
                    if self.form_member_targets.contains(target) {
                        self.set_and_notify(
                            state,
                            fold_name(name),
                            NarrowValue::Opaque(Box::new([])),
                            on_change,
                            on_kill_not_undefined,
                        );
                        return;
                    }
                    let next = self.infer_rhs_value(*value, state, body);
                    self.set_and_notify(
                        state,
                        fold_name(name),
                        next,
                        on_change,
                        on_kill_not_undefined,
                    );
                }
                _ if !self.own_module_vars.is_empty() => {
                    if let Some((base, write_target)) =
                        crate::infer::classify_self_write_target(body, *target)
                    {
                        if !self.base_ruled_out_as_module_self(base, state, body) {
                            match write_target {
                                crate::infer::SelfWriteTarget::Name(var_norm) => {
                                    if self.own_module_vars.contains(&var_norm) {
                                        self.set_and_notify(
                                            state,
                                            Name::new(var_norm.as_str()),
                                            NarrowValue::Opaque(Box::new([])),
                                            on_change,
                                            on_kill_not_undefined,
                                        );
                                    }
                                }
                                crate::infer::SelfWriteTarget::AnyDynamic => {
                                    for &var_norm in &self.own_module_vars {
                                        self.set_and_notify(
                                            state,
                                            Name::new(var_norm.as_str()),
                                            NarrowValue::Opaque(Box::new([])),
                                            on_change,
                                            on_kill_not_undefined,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn base_ruled_out_as_module_self(
        &self,
        base: ExprIdx,
        state: &NarrowState,
        body: &Body,
    ) -> bool {
        match body.expr_idx(base) {
            Expr::New { .. } | Expr::Literal(_) => true,
            Expr::Path(base_name) => state.narrowed.get(&fold_name(base_name)).is_some_and(|v| {
                let arms = match v {
                    NarrowValue::Narrowed(a) | NarrowValue::Base(a) | NarrowValue::Opaque(a) => a,
                    NarrowValue::Unknown => return false,
                };
                !arms.is_empty()
                    && arms.iter().all(|&arm| !crate::infer::type_may_be_module_self(self.db, arm))
            }),
            _ => false,
        }
    }
}

impl Transfer<NarrowState> for NarrowingTransfer<'_> {
    /// The narrowing follows a local: an assignment refused by the platform (unwritable global
    /// property or read-only form property) rebinds nothing, and a write to a writable form
    /// property drops any prior narrowing without substituting the property's type.
    fn transfer_stmt(&self, stmt_id: RawIdx, state: &NarrowState, body: &Body) -> NarrowState {
        if state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        let mut new_state = state.clone();
        self.apply_stmt_in_place(
            Idx::from_raw(stmt_id),
            &mut new_state,
            body,
            true,
            &mut |_, _| {},
            &mut |_| {},
        );
        new_state
    }

    fn transfer_stmt_in_place(&self, stmt_id: RawIdx, state: &mut NarrowState, body: &Body) {
        if state.unreachable {
            return;
        }
        self.apply_stmt_in_place(
            Idx::from_raw(stmt_id),
            state,
            body,
            true,
            &mut |_, _| {},
            &mut |_| {},
        );
    }

    fn transfer_expr(&self, expr_id: ExprId, state: &NarrowState, body: &Body) -> NarrowState {
        if state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        let mut new_state = state.clone();
        if self.dead_headers.contains(&expr_id.to_idx()) {
            return NarrowState::unreachable_bottom();
        }
        if self.syntactic_property_outputs {
            self.forget_property_outputs(body, expr_id.to_idx(), &mut new_state);
        }
        if let Some(names) = self.header_rebound.get(&expr_id.to_idx()) {
            for name in names.iter() {
                self.forget_folded(&mut new_state, name.clone());
            }
        }
        if !self.call_mutable_module_vars.is_empty()
            && self.module_mutating_headers.contains(&expr_id.to_idx())
        {
            for name in &self.call_mutable_module_vars {
                new_state.narrowed.insert(name.clone(), NarrowValue::Opaque(Box::new([])));
            }
        }
        if (!self.call_mutable_module_vars.is_empty() || !self.by_ref_params.is_empty())
            && self.not_undefined_mutating_headers.contains(&expr_id.to_idx())
        {
            for name in &self.call_mutable_module_vars {
                new_state.not_undefined.remove(name);
            }
            for param in &self.by_ref_params {
                new_state.not_undefined.remove(param);
            }
        }
        if self.exception_headers.contains(&expr_id.to_idx()) {
            new_state.exceptional = Some(match &new_state.exceptional {
                Some(prev) => merge_snapshots(prev, &new_state.narrowed, &new_state.not_undefined),
                None => VarSnapshot {
                    narrowed: new_state.narrowed.clone(),
                    not_undefined: new_state.not_undefined.clone(),
                },
            });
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
        if !edge_kind.is_executable() || state.unreachable {
            return NarrowState::unreachable_bottom();
        }
        match (edge_kind, state.pending_preproc) {
            (CfgEdgeType::TrueBranch, Some(false)) | (CfgEdgeType::FalseBranch, Some(true)) => {
                return NarrowState::unreachable_bottom();
            }
            _ => {}
        }
        if edge_kind == CfgEdgeType::Exception {
            let Some(exc) = &state.exceptional else {
                return NarrowState::unreachable_bottom();
            };
            return NarrowState {
                narrowed: exc.narrowed.clone(),
                not_undefined: exc.not_undefined.clone(),
                pending_guard: None,
                pending_preproc: None,
                unreachable: false,
                exceptional: None,
                skipped: None,
            };
        }
        if edge_kind == CfgEdgeType::FalseBranch {
            if let Some(skipped) = &state.skipped {
                return NarrowState {
                    narrowed: skipped.narrowed.clone(),
                    not_undefined: skipped.not_undefined.clone(),
                    pending_guard: None,
                    pending_preproc: None,
                    unreachable: false,
                    exceptional: None,
                    skipped: None,
                };
            }
        }
        let mut new_state = NarrowState {
            narrowed: state.narrowed.clone(),
            not_undefined: state.not_undefined.clone(),
            pending_guard: state.pending_guard.clone(),
            pending_preproc: None,
            unreachable: false,
            exceptional: None,
            skipped: None,
        };
        let pending = new_state.pending_guard.take();
        match (edge_kind, pending) {
            (CfgEdgeType::TrueBranch, Some(g)) => self.apply_guard(&mut new_state, &g, true),
            (CfgEdgeType::FalseBranch, Some(g)) => self.apply_guard(&mut new_state, &g, false),
            _ => {}
        }
        new_state
    }

    fn transfer_loop_var_bind(
        &self,
        loop_var: hir_def::BindingId,
        state: &mut NarrowState,
        body: &Body,
    ) {
        if state.unreachable {
            return;
        }
        if self.dead_loop_vars.contains(&loop_var) {
            *state = NarrowState::unreachable_bottom();
            return;
        }
        if self.for_each_loop_vars.contains(&loop_var) {
            state.skipped = Some(VarSnapshot {
                narrowed: state.narrowed.clone(),
                not_undefined: state.not_undefined.clone(),
            });
        }
        self.forget_name(state, &body.binding(loop_var).name);
        if self.exception_loop_vars.contains(&loop_var) {
            state.exceptional = Some(match &state.exceptional {
                Some(prev) => merge_snapshots(prev, &state.narrowed, &state.not_undefined),
                None => VarSnapshot {
                    narrowed: state.narrowed.clone(),
                    not_undefined: state.not_undefined.clone(),
                },
            });
        }
    }

    fn transfer_preproc_condition(
        &self,
        cond: &cfg::PreprocConditionVertex,
        state: &mut NarrowState,
        _body: &Body,
    ) {
        if state.unreachable {
            return;
        }
        let key = (cond.condition_range, cond.directive_range);
        state.pending_preproc = self.preproc_decisions.get(&key).copied().flatten();
    }

    fn follows_possible_failures(&self) -> bool {
        true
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

fn arm_set_from_type_id<DB: TypeKernelDb + ?Sized>(db: &DB, id: TypeId) -> Box<[TypeId]> {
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

fn fold_name(n: &Name) -> Name {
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

/// The narrowing of one body: the per-block dataflow result together with per-variable
/// statement deltas inside basic blocks, multi-root header deltas (`Для` lower→upper bound),
/// and the call expressions that may rebind variables within a single expression tree.
///
/// Storing only per-variable change points keeps memory linear in the number of mutations
/// inside straight-line blocks (instead of quadratic full-map snapshots).
pub(crate) type BlockVarDeltas = FxHashMap<Name, Box<[(u32, NarrowValue)]>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NarrowSolution {
    pub(crate) result: dataflow::DataflowResult<NarrowState>,
    pub(crate) stmt_pos: FxHashMap<StmtIdx, u32>,
    pub(crate) block_deltas: FxHashMap<cfg::NodeIndex, BlockVarDeltas>,
    pub(crate) header_deltas: FxHashMap<ExprIdx, FxHashMap<Name, NarrowValue>>,
    /// Per basic block, the earliest statement index that kills a variable's `not_undefined` fact.
    pub(crate) block_not_undefined_kills: FxHashMap<cfg::NodeIndex, FxHashMap<Name, u32>>,
    /// Per non-first root of a multi-root `LoopEntry`, variables whose `not_undefined` fact was
    /// killed by an earlier root of the same loop entry.
    pub(crate) header_not_undefined_kills: FxHashMap<ExprIdx, FxHashSet<Name>>,
    pub(crate) rebound_calls: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Per call expression, direct argument-rebound names (excluding indirect module-mutating
    /// calls) used when checking `not_undefined` hazards within a single expression tree.
    pub(crate) arg_rebound_calls: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Calls that may mutate module/caller state (excludes constructors, unshadowed guard
    /// built-ins, and pure state-free platform globals).
    pub(crate) not_undefined_mutating_calls: FxHashSet<ExprIdx>,
    pub(crate) shadowed_guards: FxHashSet<Name>,
    pub(crate) by_ref_params: FxHashSet<Name>,
    pub(crate) own_module_vars: FxHashSet<Name>,
    pub(crate) call_mutable_module_vars: FxHashSet<Name>,
    syntactic_property_outputs: bool,
    pub(crate) expr_index: NarrowExprIndex,
}

impl NarrowSolution {
    fn new(
        transfer: &NarrowingTransfer<'_>,
        body: &Body,
        result: dataflow::DataflowResult<NarrowState>,
        arg_rebound_calls_by_expr: &FxHashMap<ExprIdx, Vec<Name>>,
        module_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
        not_undefined_mutating_calls_by_node: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
        expr_index: NarrowExprIndex,
    ) -> Self {
        let mut stmt_pos = FxHashMap::default();
        let mut block_deltas = FxHashMap::default();
        let mut header_deltas = FxHashMap::default();
        let mut block_not_undefined_kills = FxHashMap::default();
        let mut header_not_undefined_kills = FxHashMap::default();
        let mut rebound_call_sets: FxHashMap<ExprIdx, FxHashSet<Name>> = FxHashMap::default();
        let mut not_undefined_mutating_calls: FxHashSet<ExprIdx> = FxHashSet::default();
        for (node, vertex) in result.cfg().vertices() {
            let Some(block_in) = result.block_in(node) else {
                continue;
            };
            if block_in.unreachable {
                continue;
            }
            if !transfer.call_mutable_module_vars.is_empty() {
                if let Some(calls) = module_mutating_calls.get(&node) {
                    for &call in calls {
                        rebound_call_sets
                            .entry(call)
                            .or_default()
                            .extend(transfer.call_mutable_module_vars.iter().cloned());
                    }
                }
            }
            if !transfer.by_ref_params.is_empty() || !transfer.call_mutable_module_vars.is_empty() {
                if let Some(calls) = not_undefined_mutating_calls_by_node.get(&node) {
                    not_undefined_mutating_calls.extend(calls.iter().copied());
                }
            }
            match vertex {
                cfg::CfgVertex::BasicBlock(block) => {
                    let mut state = block_in.clone();
                    let mut per_var: FxHashMap<Name, Vec<(u32, NarrowValue)>> =
                        FxHashMap::default();
                    let mut kills: FxHashMap<Name, u32> = FxHashMap::default();
                    for (idx, &stmt_id) in block.statements().iter().enumerate() {
                        let pos = idx as u32;
                        stmt_pos.insert(stmt_id.to_idx(), pos);
                        if state.unreachable {
                            break;
                        }
                        transfer.apply_stmt_in_place(
                            stmt_id.to_idx(),
                            &mut state,
                            body,
                            false,
                            &mut |folded, val| {
                                per_var.entry(folded.clone()).or_default().push((pos, val.clone()));
                            },
                            &mut |folded| {
                                kills.entry(folded.clone()).or_insert(pos);
                            },
                        );
                    }
                    if !per_var.is_empty() {
                        let boxed =
                            per_var.into_iter().map(|(k, v)| (k, v.into_boxed_slice())).collect();
                        block_deltas.insert(node, boxed);
                    }
                    if !kills.is_empty() {
                        block_not_undefined_kills.insert(node, kills);
                    }
                }
                cfg::CfgVertex::LoopEntry(entry) if entry.roots().len() > 1 => {
                    let mut state = block_in.clone();
                    for (idx, &root_id) in entry.roots().iter().enumerate() {
                        if idx > 0 {
                            let mut changed = FxHashMap::default();
                            for (k, v) in &state.narrowed {
                                if block_in.narrowed.get(k) != Some(v) {
                                    changed.insert(k.clone(), v.clone());
                                }
                            }
                            if !changed.is_empty() {
                                header_deltas.insert(root_id.to_idx(), changed);
                            }
                            let killed: FxHashSet<Name> = block_in
                                .not_undefined
                                .iter()
                                .filter(|k| !state.not_undefined.contains(*k))
                                .cloned()
                                .collect();
                            if !killed.is_empty() {
                                header_not_undefined_kills.insert(root_id.to_idx(), killed);
                            }
                        }
                        transfer.transfer_expr_in_place(root_id, &mut state, body);
                    }
                }
                _ => {}
            }
        }
        for (&call, names) in arg_rebound_calls_by_expr {
            rebound_call_sets.entry(call).or_default().extend(names.iter().cloned());
        }
        let rebound_calls = rebound_call_sets
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect::<Vec<_>>().into_boxed_slice()))
            .collect();
        let arg_rebound_calls = arg_rebound_calls_by_expr
            .iter()
            .map(|(&k, v)| (k, v.clone().into_boxed_slice()))
            .collect();
        Self {
            result,
            stmt_pos,
            block_deltas,
            header_deltas,
            block_not_undefined_kills,
            header_not_undefined_kills,
            rebound_calls,
            arg_rebound_calls,
            not_undefined_mutating_calls,
            shadowed_guards: transfer.shadowed_guard_callees.clone(),
            by_ref_params: transfer.by_ref_params.clone(),
            own_module_vars: transfer
                .own_module_vars
                .iter()
                .map(|norm| Name::new(norm.as_str()))
                .collect(),
            call_mutable_module_vars: transfer.call_mutable_module_vars.iter().cloned().collect(),
            syntactic_property_outputs: transfer.syntactic_property_outputs,
            expr_index,
        }
    }

    fn join_with(&mut self, other: Self) {
        self.stmt_pos.extend(other.stmt_pos);
        let nodes: Vec<(cfg::NodeIndex, Vec<ExprIdx>)> = self
            .result
            .cfg()
            .vertices()
            .filter_map(|(node, v)| match v {
                cfg::CfgVertex::BasicBlock(_) => Some((node, Vec::new())),
                cfg::CfgVertex::LoopEntry(entry) if entry.roots().len() > 1 => {
                    Some((node, entry.roots().iter().skip(1).map(|r| r.to_idx()).collect()))
                }
                _ => None,
            })
            .collect();
        for (node, loop_roots) in nodes {
            let a_in = self.result.block_in(node).filter(|s| !s.unreachable);
            let b_in = other.result.block_in(node).filter(|s| !s.unreachable);
            match (a_in, b_in) {
                (_, None) => {}
                (None, Some(_)) => {
                    if let Some(deltas) = other.block_deltas.get(&node) {
                        self.block_deltas.insert(node, deltas.clone());
                    }
                    if let Some(kills) = other.block_not_undefined_kills.get(&node) {
                        self.block_not_undefined_kills.insert(node, kills.clone());
                    }
                    for root in loop_roots {
                        if let Some(h) = other.header_deltas.get(&root) {
                            self.header_deltas.insert(root, h.clone());
                        }
                        if let Some(hk) = other.header_not_undefined_kills.get(&root) {
                            self.header_not_undefined_kills.insert(root, hk.clone());
                        }
                    }
                }
                (Some(a_state), Some(b_state)) => {
                    let a_map = self.block_deltas.get(&node);
                    let b_map = other.block_deltas.get(&node);
                    if a_map.is_some() || b_map.is_some() {
                        let mut vars: FxHashSet<Name> = FxHashSet::default();
                        if let Some(m) = a_map {
                            vars.extend(m.keys().cloned());
                        }
                        if let Some(m) = b_map {
                            vars.extend(m.keys().cloned());
                        }
                        let mut merged_node: BlockVarDeltas = FxHashMap::default();
                        for var in vars {
                            let a_entries =
                                a_map.and_then(|m| m.get(&var)).map(|s| &s[..]).unwrap_or(&[]);
                            let b_entries =
                                b_map.and_then(|m| m.get(&var)).map(|s| &s[..]).unwrap_or(&[]);
                            let mut positions: Vec<u32> =
                                Vec::with_capacity(a_entries.len() + b_entries.len());
                            positions.extend(a_entries.iter().map(|(p, _)| *p));
                            positions.extend(b_entries.iter().map(|(p, _)| *p));
                            positions.sort_unstable();
                            positions.dedup();
                            fn val_at<'a>(
                                entries: &'a [(u32, NarrowValue)],
                                init: Option<&'a NarrowValue>,
                                pos: u32,
                            ) -> Option<&'a NarrowValue> {
                                let idx = entries.partition_point(|(p, _)| *p <= pos);
                                if idx > 0 {
                                    Some(&entries[idx - 1].1)
                                } else {
                                    init
                                }
                            }
                            let mut out: Vec<(u32, NarrowValue)> = Vec::new();
                            let mut prev = join_narrow_values(
                                a_state.narrowed.get(&var),
                                b_state.narrowed.get(&var),
                            );
                            for pos in positions {
                                let joined = join_narrow_values(
                                    val_at(a_entries, a_state.narrowed.get(&var), pos),
                                    val_at(b_entries, b_state.narrowed.get(&var), pos),
                                );
                                if joined != prev {
                                    out.push((
                                        pos,
                                        joined
                                            .clone()
                                            .unwrap_or_else(|| NarrowValue::Opaque(Box::new([]))),
                                    ));
                                    prev = joined;
                                }
                            }
                            if !out.is_empty() {
                                merged_node.insert(var, out.into_boxed_slice());
                            }
                        }
                        if merged_node.is_empty() {
                            self.block_deltas.remove(&node);
                        } else {
                            self.block_deltas.insert(node, merged_node);
                        }
                    }
                    let a_kills = self.block_not_undefined_kills.get(&node);
                    let b_kills = other.block_not_undefined_kills.get(&node);
                    if a_kills.is_some() || b_kills.is_some() {
                        let mut merged_kills: FxHashMap<Name, u32> = FxHashMap::default();
                        if let Some(m) = a_kills {
                            for (k, &pos) in m {
                                if a_state.not_undefined.contains(k)
                                    && b_state.not_undefined.contains(k)
                                {
                                    merged_kills.insert(k.clone(), pos);
                                }
                            }
                        }
                        if let Some(m) = b_kills {
                            for (k, &pos) in m {
                                if a_state.not_undefined.contains(k)
                                    && b_state.not_undefined.contains(k)
                                {
                                    merged_kills
                                        .entry(k.clone())
                                        .and_modify(|existing| *existing = (*existing).min(pos))
                                        .or_insert(pos);
                                }
                            }
                        }
                        if merged_kills.is_empty() {
                            self.block_not_undefined_kills.remove(&node);
                        } else {
                            self.block_not_undefined_kills.insert(node, merged_kills);
                        }
                    }
                    for root in loop_roots {
                        let a_h = self.header_deltas.get(&root);
                        let b_h = other.header_deltas.get(&root);
                        if a_h.is_some() || b_h.is_some() {
                            let mut vars: FxHashSet<Name> = FxHashSet::default();
                            if let Some(m) = a_h {
                                vars.extend(m.keys().cloned());
                            }
                            if let Some(m) = b_h {
                                vars.extend(m.keys().cloned());
                            }
                            let mut merged_h: FxHashMap<Name, NarrowValue> = FxHashMap::default();
                            for var in vars {
                                let av = a_h
                                    .and_then(|m| m.get(&var))
                                    .or_else(|| a_state.narrowed.get(&var));
                                let bv = b_h
                                    .and_then(|m| m.get(&var))
                                    .or_else(|| b_state.narrowed.get(&var));
                                let joined = join_narrow_values(av, bv)
                                    .unwrap_or_else(|| NarrowValue::Opaque(Box::new([])));
                                merged_h.insert(var, joined);
                            }
                            if !merged_h.is_empty() {
                                self.header_deltas.insert(root, merged_h);
                            }
                        }
                        let a_hk = self.header_not_undefined_kills.get(&root);
                        let b_hk = other.header_not_undefined_kills.get(&root);
                        if a_hk.is_some() || b_hk.is_some() {
                            let mut merged_hk: FxHashSet<Name> = FxHashSet::default();
                            for set in [a_hk, b_hk].into_iter().flatten() {
                                merged_hk.extend(
                                    set.iter()
                                        .filter(|k| {
                                            a_state.not_undefined.contains(*k)
                                                && b_state.not_undefined.contains(*k)
                                        })
                                        .cloned(),
                                );
                            }
                            if merged_hk.is_empty() {
                                self.header_not_undefined_kills.remove(&root);
                            } else {
                                self.header_not_undefined_kills.insert(root, merged_hk);
                            }
                        }
                    }
                }
            }
        }
        fn merge_call_name_maps(
            dst: &mut FxHashMap<ExprIdx, Box<[Name]>>,
            src: FxHashMap<ExprIdx, Box<[Name]>>,
        ) {
            for (call, names) in src {
                match dst.entry(call) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(names);
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        let mut set: FxHashSet<Name> = slot.get().iter().cloned().collect();
                        set.extend(names.iter().cloned());
                        *slot.get_mut() = set.into_iter().collect::<Vec<_>>().into_boxed_slice();
                    }
                }
            }
        }
        merge_call_name_maps(&mut self.rebound_calls, other.rebound_calls);
        merge_call_name_maps(&mut self.arg_rebound_calls, other.arg_rebound_calls);
        self.not_undefined_mutating_calls.extend(other.not_undefined_mutating_calls);
        self.by_ref_params.extend(other.by_ref_params);
        self.own_module_vars.extend(other.own_module_vars);
        self.call_mutable_module_vars.extend(other.call_mutable_module_vars);
        self.result.join_with(&other.result);
    }

    /// The flow value for `name` on entry to `stmt` (in a basic block) or `root` (in a
    /// multi-root loop entry) of `vertex`.
    fn get_value_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> Option<&NarrowValue> {
        let folded = fold_name(name);
        if let Some(stmt) = stmt {
            if let Some(pos) = self.stmt_pos.get(&stmt).copied() {
                if let Some(entries) =
                    self.block_deltas.get(&vertex).and_then(|map| map.get(&folded))
                {
                    let idx = entries.partition_point(|(write_pos, _)| *write_pos < pos);
                    if idx > 0 {
                        return Some(&entries[idx - 1].1);
                    }
                }
            }
        } else if let Some(val) = self.header_deltas.get(&root).and_then(|map| map.get(&folded)) {
            return Some(val);
        }
        self.result.block_in(vertex)?.narrowed.get(&folded)
    }

    /// The narrowed arm slice for `name` on entry to `stmt` (in a basic block) or `root` (in a
    /// multi-root loop entry) of `vertex`.
    fn get_arms_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> Option<&[TypeId]> {
        narrow_value_arms(self.get_value_at(vertex, stmt, root, name)?)
    }

    /// Whether `name` is proven `<> Неопределено` on entry to `stmt` (in a basic block) or `root`
    /// (in a header/loop entry) of `vertex`.
    fn is_not_undefined_at(
        &self,
        vertex: cfg::NodeIndex,
        stmt: Option<StmtIdx>,
        root: ExprIdx,
        name: &Name,
    ) -> bool {
        let Some(block_in) = self.result.block_in(vertex) else {
            return false;
        };
        let folded = fold_name(name);
        if !block_in.not_undefined.contains(&folded) {
            return false;
        }
        if let Some(stmt) = stmt {
            if let Some(pos) = self.stmt_pos.get(&stmt).copied() {
                if self
                    .block_not_undefined_kills
                    .get(&vertex)
                    .and_then(|kills| kills.get(&folded))
                    .is_some_and(|&kill_pos| kill_pos < pos)
                {
                    return false;
                }
            }
        } else if self
            .header_not_undefined_kills
            .get(&root)
            .is_some_and(|killed| killed.contains(&folded))
        {
            return false;
        }
        true
    }

    /// Whether any call inside `within` recorded in `self.rebound_calls` for `name` may run
    /// before `read`.
    pub(crate) fn expr_has_rebound_call_before_read(
        &self,
        body: &Body,
        within: ExprIdx,
        read: ExprId,
        name: &Name,
    ) -> bool {
        if self.rebound_calls.is_empty() {
            return false;
        }
        let folded = fold_name(name);
        expr_has_matching_call_before_read(body, within, within, read, &|expr| {
            self.rebound_calls.get(&expr).is_some_and(|names| names.iter().any(|n| n == &folded))
        })
    }

    /// Total number of per-variable statement delta entries retained across basic blocks.
    pub fn recorded_statement_states(&self) -> usize {
        self.block_deltas.values().flat_map(|m| m.values()).map(|v| v.len()).sum()
    }

    /// Number of call expressions retained for intra-expression invalidation.
    pub fn recorded_rebound_calls(&self) -> usize {
        self.rebound_calls.len()
    }

    /// Prebuilt inverted expression → CFG vertex index for O(1) lookups.
    pub fn expr_index(&self) -> &NarrowExprIndex {
        &self.expr_index
    }
}

impl std::ops::Deref for NarrowSolution {
    type Target = dataflow::DataflowResult<NarrowState>;

    fn deref(&self) -> &Self::Target {
        &self.result
    }
}

/// Computes the distinct preprocessor truth-vector classes for `body` under
/// `(possible_env, server_true, server_false)`. Returns an empty vector when `cfg` has no
/// `PreprocCondition` vertices so callers run a single solve.
fn preproc_decision_classes(
    cfg: &cfg::ControlFlowGraph,
    body: &Body,
    possible_env: Option<hir_def::execution_env::EnvFlags>,
    server_true: hir_def::execution_env::EnvFlags,
    server_false: hir_def::execution_env::EnvFlags,
) -> Vec<FxHashMap<PreprocKey, Option<bool>>> {
    use hir_def::execution_env::EnvFlags;
    use hir_def::preproc_condition::PreprocCondition;

    let has_preproc = cfg.vertices().any(|(_, v)| matches!(v, cfg::CfgVertex::PreprocCondition(_)));
    if !has_preproc {
        return Vec::new();
    }
    let mut conds: Vec<(PreprocKey, PreprocCondition)> = Vec::new();
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::PreprocIf(pre) = stmt {
            conds.push(((pre.condition_range, Some(pre.directive_range)), pre.condition.clone()));
            for (idx, (cond_range, dir_range, _)) in pre.elsif_branches.iter().enumerate() {
                let cond =
                    pre.elsif_conditions.get(idx).cloned().unwrap_or(PreprocCondition::Unknown);
                conds.push(((*cond_range, Some(*dir_range)), cond));
            }
        }
    }
    if conds.is_empty() {
        return Vec::new();
    }
    let mut pairs: Vec<(EnvFlags, bool)> = Vec::new();
    for env in server_true.iter() {
        pairs.push((env, true));
    }
    for env in server_false.iter() {
        pairs.push((env, false));
    }
    if pairs.is_empty() {
        return Vec::new();
    }
    let mut seen: Vec<Vec<Option<bool>>> = Vec::new();
    for (env, server) in pairs {
        let vec: Vec<Option<bool>> = conds
            .iter()
            .map(|(_, cond)| {
                if cond.is_contradiction() {
                    Some(false)
                } else if PreprocCondition::Not(Box::new(cond.clone())).is_contradiction() {
                    Some(true)
                } else {
                    cond.eval_with(env, Some(server))
                }
            })
            .collect();
        if !seen.contains(&vec) {
            seen.push(vec);
        }
    }
    // In a config-less file (`possible_env == None`), also evaluate mobile-application runtimes
    // outside `EnvFlags` whenever a condition mentions one of those symbols.
    if possible_env.is_none() && conds.iter().any(|(_, c)| c.mentions_mobile_app()) {
        use hir_def::preproc_condition::PreprocSymbol;

        let mut mobile_runtimes = Vec::new();
        if !server_false.is_empty() {
            mobile_runtimes.push(PreprocSymbol::MobileAppClient);
        }
        if !server_true.is_empty() {
            mobile_runtimes.push(PreprocSymbol::MobileAppServer);
            mobile_runtimes.push(PreprocSymbol::MobileStandaloneServer);
        }
        for runtime in mobile_runtimes {
            let row: Vec<Option<bool>> = conds
                .iter()
                .map(|(_, cond)| {
                    if cond.is_contradiction() {
                        Some(false)
                    } else if PreprocCondition::Not(Box::new(cond.clone())).is_contradiction() {
                        Some(true)
                    } else {
                        cond.eval_mobile_app(runtime)
                    }
                })
                .collect();
            if !seen.contains(&row) {
                seen.push(row);
            }
        }
    }
    seen.into_iter()
        .map(|row| conds.iter().zip(row).map(|((key, _), verdict)| (*key, verdict)).collect())
        .collect()
}

#[allow(clippy::too_many_arguments, reason = "the solver's own inputs, prepared by its callers")]
fn solve_narrow_solution(
    cfg: Arc<cfg::ControlFlowGraph>,
    body: &Body,
    transfer: NarrowingTransfer<'_>,
    env_modes: (
        Option<hir_def::execution_env::EnvFlags>,
        hir_def::execution_env::EnvFlags,
        hir_def::execution_env::EnvFlags,
    ),
    arg_rebound_calls: &FxHashMap<ExprIdx, Vec<Name>>,
    module_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    not_undefined_mutating_calls: &FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    body_clone_ns: &mut u128,
) -> Option<NarrowSolution> {
    let (possible_env, server_true, server_false) = env_modes;
    let initial = if server_true.is_empty() && server_false.is_empty() {
        NarrowState::unreachable_bottom()
    } else {
        NarrowState::from_base_types(transfer.db, &transfer.base_types)
    };
    let classes = preproc_decision_classes(&cfg, body, possible_env, server_true, server_false);
    if classes.is_empty() {
        let fold_transfer = transfer.clone();
        let clone_start = Instant::now();
        let body_cloned = body.clone();
        *body_clone_ns += clone_start.elapsed().as_nanos();
        let mut solver = dataflow::DataflowSolver::new(cfg, body_cloned, transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_inflationary_join(true);
        solver.set_initial_state(initial);
        let result = solver.solve().filter(|r| r.converged())?;
        let expr_index = NarrowExprIndex::build(body, result.cfg());
        return Some(NarrowSolution::new(
            &fold_transfer,
            body,
            result,
            arg_rebound_calls,
            module_mutating_calls,
            not_undefined_mutating_calls,
            expr_index,
        ));
    }
    let mut merged: Option<NarrowSolution> = None;
    for decisions in classes {
        let class_locals = crate::infer::active_local_bindings_for_preproc(
            body,
            &transfer.dead_stmts,
            Some(&decisions),
        );
        let class_transfer = transfer.clone().with_preproc_decisions(decisions, &class_locals);
        let fold_transfer = class_transfer.clone();
        let clone_start = Instant::now();
        let body_cloned = body.clone();
        *body_clone_ns += clone_start.elapsed().as_nanos();
        let mut solver =
            dataflow::DataflowSolver::new(Arc::clone(&cfg), body_cloned, class_transfer);
        solver.set_bottom_factory(NarrowState::unreachable_bottom);
        solver.set_inflationary_join(true);
        solver.set_initial_state(initial.clone());
        let part_result = solver.solve().filter(|r| r.converged())?;
        let expr_index = if merged.is_none() {
            NarrowExprIndex::build(body, part_result.cfg())
        } else {
            NarrowExprIndex::default()
        };
        let part = NarrowSolution::new(
            &fold_transfer,
            body,
            part_result,
            arg_rebound_calls,
            module_mutating_calls,
            not_undefined_mutating_calls,
            expr_index,
        );
        match &mut merged {
            Some(acc) => acc.join_with(part),
            None => merged = Some(part),
        }
    }
    merged
}

/// Narrowing over `body` along `cfg`, the graph its caller holds for it.
pub fn narrow_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    cfg: Arc<cfg::ControlFlowGraph>,
    base_types: FxHashMap<Name, TypeId>,
) -> Option<NarrowSolution> {
    let transfer = NarrowingTransfer::new(db, base_types).with_cfg_metadata(&cfg, body);
    let (st, sf) =
        hir_def::execution_env::initial_server_mode_envs(hir_def::execution_env::EnvFlags::ALL);
    let mut body_clone_ns = 0u128;
    solve_narrow_solution(
        cfg,
        body,
        transfer,
        (None, st, sf),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &FxHashMap::default(),
        &mut body_clone_ns,
    )
}

pub use crate::narrow_queries::{
    method_narrow_query, module_code_narrow_query, narrow_query, set_narrow_lru_capacity,
};

pub(crate) fn narrow_query_inner(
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
    let (body_arc, cfg): (&Arc<Body>, _) = match owner {
        DefWithBodyId::ModuleCode => {
            (db.module_bodies_ref(module_id).module_code_arc()?, db.module_code_cfg(file_id))
        }
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: module_id, local_id };
            db.interface_method(method)?;
            let input = MethodIdInput::new(db, method);
            (db.method_body_ref(input), db.method_cfg(input))
        }
    };
    let body: &Body = body_arc;
    let resolve_ns = resolve_start.elapsed().as_nanos();

    let infer_start = Instant::now();
    let infer_routed = crate::infer::infer_owner(db, file_id, owner);
    let per_body_types = Some(infer_routed.expr_types());
    let infer_ns = infer_start.elapsed().as_nanos();

    let base_types_start = Instant::now();
    let base_types =
        build_base_types_for_body(db, body, per_body_types, Some(infer_routed.binding_types()));
    let base_types_ns = base_types_start.elapsed().as_nanos();

    let mut body_clone_ns = 0u128;

    let solve_start = Instant::now();
    let rejected_targets: FxHashSet<ExprIdx> =
        infer_routed.rejected_assignment_targets().iter().map(|id| id.to_idx()).collect();
    let form_member_targets: FxHashSet<ExprIdx> = infer_routed
        .assignment_target_resolutions()
        .iter()
        .filter_map(|(expr_id, resolution)| match resolution {
            crate::infer::BareNameResolution::Resolved {
                origin: crate::infer::BareNameOrigin::FormMember,
                ..
            } => Some(expr_id.to_idx()),
            _ => None,
        })
        .collect();
    let dead_stmts: FxHashSet<StmtIdx> =
        infer_routed.dead_stmts().iter().map(|s| s.to_idx()).collect();
    let shadowed_guard_callees = shadowed_guard_callees(db, file_id, owner, body);
    let shared_vars = crate::infer::module_variable_names(db, file_id, body, &dead_stmts);
    let shadowed_pure_globals =
        if !shared_vars.call_mutable.is_empty() || body.params().any(|p| !body.binding(p).is_val) {
            shadowed_pure_global_callees(db, file_id, owner, body)
        } else {
            FxHashSet::default()
        };
    let flow = match owner {
        DefWithBodyId::ModuleCode => {
            crate::body_flow::BodyFlow::for_module_code(db, file_id, body_arc)
        }
        DefWithBodyId::Method(local_id) => {
            let method = hir_def::MethodId { module: module_id, local_id };
            crate::body_flow::BodyFlow::for_method(db, MethodIdInput::new(db, method), body_arc)
        }
    };
    let call_rebound = call_rebound_names(
        db,
        &flow,
        &cfg,
        &infer_routed,
        &shared_vars.call_mutable,
        &shadowed_guard_callees,
        &shadowed_pure_globals,
        &dead_stmts,
    )?;
    let arg_rebound_calls = call_rebound.arg_calls.clone();
    let module_mutating_calls = call_rebound.module_mutating_calls.clone();
    let not_undefined_mutating_calls = call_rebound.not_undefined_mutating_calls.clone();
    let transfer = NarrowingTransfer::new(db, base_types)
        .with_cfg_metadata(&cfg, body)
        .with_expr_types(infer_routed.expr_types())
        .with_rejected_targets(rejected_targets)
        .with_form_member_targets(form_member_targets)
        .with_call_rebound(call_rebound)
        .with_shadowed_guard_callees(shadowed_guard_callees)
        .with_shared_module_vars(shared_vars)
        .with_dead_stmts(dead_stmts, body);
    let env_modes = crate::infer::owner_possible_env_modes(db, file_id, owner);
    let solved = solve_narrow_solution(
        cfg,
        body,
        transfer,
        env_modes,
        &arg_rebound_calls,
        &module_mutating_calls,
        &not_undefined_mutating_calls,
        &mut body_clone_ns,
    );
    let solve_ns = solve_start.elapsed().as_nanos().saturating_sub(body_clone_ns);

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

/// Pure state-free platform global functions (canonical Russian names in `bsl-platform`) that
/// cannot execute arbitrary BSL callbacks or mutate caller-owned module variables.
fn is_pure_state_free_platform_global(canonical_name: &str) -> bool {
    matches!(
        canonical_name,
        // String operations
        "СтрДлина"
            | "СокрЛ"
            | "СокрП"
            | "СокрЛП"
            | "Лев"
            | "Прав"
            | "Сред"
            | "ВРег"
            | "НРег"
            | "ТРег"
            | "Символ"
            | "КодСимвола"
            | "ПустаяСтрока"
            | "Найти"
            | "СтрНайти"
            | "СтрЗаменить"
            | "СтрЧислоВхождений"
            | "СтрЧислоСтрок"
            | "СтрПолучитьСтроку"
            | "СтрНачинаетсяС"
            | "СтрЗаканчиваетсяНа"
            | "СтрСравнить"
            | "СтрРазделить"
            | "СтрСоединить"
            | "СтрШаблон"
            | "СтрНайтиПоРегулярномуВыражению"
            | "СтрЗаменитьПоРегулярномуВыражению"
            | "СтрНайтиВсеПоРегулярномуВыражению"
            | "СтрПодобнаПоРегулярномуВыражению"
            // Math
            | "Мин"
            | "Макс"
            | "Окр"
            | "Цел"
            | "Pow"
            | "Sqrt"
            | "Sin"
            | "Cos"
            | "Tan"
            | "ASin"
            | "ACos"
            | "ATan"
            | "Exp"
            | "Log"
            | "Log10"
            // Date & time
            | "Год"
            | "Месяц"
            | "День"
            | "Час"
            | "Минута"
            | "Секунда"
            | "НачалоГода"
            | "НачалоКвартала"
            | "НачалоМесяца"
            | "НачалоНедели"
            | "НачалоДня"
            | "НачалоЧаса"
            | "НачалоМинуты"
            | "КонецГода"
            | "КонецКвартала"
            | "КонецМесяца"
            | "КонецНедели"
            | "КонецДня"
            | "КонецЧаса"
            | "КонецМинуты"
            | "ДеньНедели"
            | "ДеньГода"
            | "НеделяГода"
            | "ДобавитьМесяц"
            | "ТекущаяДата"
            | "ТекущаяДатаСеанса"
            | "ТекущаяУниверсальнаяДата"
            | "ТекущаяУниверсальнаяДатаВМиллисекундах"
            | "МестноеВремя"
            | "УниверсальноеВремя"
            // Type, conversion & formatting
            | "Число"
            | "Булево"
            | "Дата"
            | "Строка"
            | "Тип"
            | "ТипЗнч"
            | "ЗначениеЗаполнено"
            | "Формат"
            | "НСтр"
            | "ЧислоПрописью"
            | "ПредставлениеПериода"
            | "ЧислоИзДвоичнойСтроки"
            | "ЧислоИзШестнадцатеричнойСтроки"
            | "XMLСтрока"
            | "XMLЗначение"
            | "XMLТип"
            | "XMLТипЗнч"
            | "КодироватьСтроку"
            | "РаскодироватьСтроку"
            | "Base64Строка"
            | "Base64Значение"
    )
}

fn shadowed_pure_global_callees(
    db: &dyn HirDatabase,
    file_id: FileId,
    owner: DefWithBodyId,
    body: &Body,
) -> FxHashSet<Name> {
    let platform = bsl_platform::PlatformData::instance();
    let mut seen: FxHashSet<Name> = FxHashSet::default();
    let mut used: Vec<Name> = Vec::new();
    for (_, expr) in body.exprs_iter() {
        let Expr::Call { callee, .. } = expr else { continue };
        let Expr::Path(name) = body.expr_idx(*callee) else { continue };
        let Some(func) = platform.get_global_function(name.as_str()) else { continue };
        if is_pure_state_free_platform_global(&func.name) && seen.insert(fold_name(name)) {
            used.push(name.clone());
        }
    }
    if used.is_empty() {
        return FxHashSet::default();
    }
    crate::infer::shadowed_call_names(db, file_id, owner, &used).iter().map(fold_name).collect()
}

fn is_pure_platform_global_call(
    body: &Body,
    call: ExprId,
    call_bindings: &FxHashMap<ExprId, Option<&crate::infer::CallArgBinding>>,
    shadowed_pure_globals: &FxHashSet<Name>,
) -> bool {
    let Expr::Call { callee, .. } = body.expr(call) else {
        return false;
    };
    let Expr::Path(name) = body.expr_idx(*callee) else {
        return false;
    };
    if shadowed_pure_globals.contains(&fold_name(name)) {
        return false;
    }
    let Some(Some(binding)) = call_bindings.get(&ExprId::from_idx(*callee)) else {
        return false;
    };
    let sigs = binding.candidate.candidates.as_slice();
    if sigs.is_empty() {
        return false;
    }
    let platform = bsl_platform::PlatformData::instance();
    sigs.iter().all(|sig| {
        let crate::call_resolution::CandidateId::Builtin {
            callable: crate::call_resolution::BuiltinCallableId::PlatformGlobal(fn_id),
            ..
        } = sig.id
        else {
            return false;
        };
        platform
            .global_function_by_id(fn_id)
            .is_some_and(|func| is_pure_state_free_platform_global(&func.name))
    })
}

/// The names a call, or `Выполнить`, may write back, by the place that evaluates it.
#[derive(Default, Clone)]
struct CallRebound {
    /// Per statement, for the expressions a statement evaluates itself.
    stmts: FxHashMap<StmtIdx, Box<[Name]>>,
    /// Per header expression: the condition of `Если`, `ИначеЕсли` and `Пока`, the bounds of
    /// `Для`, the collection of `Для Каждого`.
    headers: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Per call expression, argument-rebound names for intra-expression invalidation.
    arg_calls: FxHashMap<ExprIdx, Vec<Name>>,
    /// Per CFG vertex, non-constructor/non-guard calls that invalidate narrowed module variables
    /// (resolved per compilation-environment class in `NarrowSolution::new`).
    module_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    /// Statements containing a non-constructor, non-guard call or `Выполнить`.
    module_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a non-constructor, non-guard call.
    module_mutating_headers: FxHashSet<ExprIdx>,
    /// Per CFG vertex, calls that may mutate module/caller state for `not_undefined` facts
    /// (excludes constructors, unshadowed guard built-ins, and pure state-free platform globals).
    not_undefined_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    /// Statements containing `Выполнить` or a call that may invalidate `not_undefined` on
    /// module variables / by-ref parameters.
    not_undefined_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a call that may invalidate `not_undefined` on module
    /// variables / by-ref parameters.
    not_undefined_mutating_headers: FxHashSet<ExprIdx>,
}

/// The names a call in each evaluation point, or `Выполнить`, may write back.
///
/// The verdict is `possible_writes::rebinding`, the one inference and the argument diagnostics
/// ask: a `Знач` parameter and a constructor argument are not writes. For module-level `Перем`
/// variables, any non-constructor, non-guard call can overwrite narrowed module state; for
/// `not_undefined` facts on module variables and by-reference parameters, pure state-free
/// platform globals are additionally exempted.
#[allow(clippy::too_many_arguments, reason = "each argument is a separate source of rebinding")]
fn call_rebound_names(
    db: &dyn HirDatabase,
    flow: &crate::body_flow::BodyFlow,
    cfg: &cfg::ControlFlowGraph,
    inferred: &crate::infer::InferOwnerResult,
    module_vars: &FxHashSet<Name>,
    shadowed_guards: &FxHashSet<Name>,
    shadowed_pure_globals: &FxHashSet<Name>,
    dead_stmts: &FxHashSet<StmtIdx>,
) -> Option<CallRebound> {
    use crate::possible_writes::{rebinding, Rebinding};
    use dataflow::reaching_defs::{DefSite, WriteEventKind};
    use hir_def::body::events::EvalPoint;

    let body = flow.body();
    let defs = flow.executable_reaching_defs(db)?;
    let bindings = inferred.call_arg_bindings();

    let has_module_vars = !module_vars.is_empty();
    let track_mutating_calls = has_module_vars || body.params().any(|p| !body.binding(p).is_val);
    let mut call_bindings: FxHashMap<ExprId, Option<&crate::infer::CallArgBinding>> =
        FxHashMap::default();
    if track_mutating_calls {
        for binding in bindings {
            call_bindings
                .entry(binding.call_expr)
                .and_modify(|slot| *slot = None)
                .or_insert(Some(binding));
        }
    }
    let mut stmt_to_node: FxHashMap<StmtIdx, cfg::NodeIndex> = FxHashMap::default();
    let mut header_to_node: FxHashMap<ExprIdx, cfg::NodeIndex> = FxHashMap::default();
    if track_mutating_calls {
        for (node, vertex) in cfg.vertices() {
            match vertex {
                cfg::CfgVertex::BasicBlock(bb) => {
                    for &s in bb.statements() {
                        stmt_to_node.insert(s.to_idx(), node);
                    }
                }
                cfg::CfgVertex::Conditional(v) => {
                    header_to_node.insert(v.condition.to_idx(), node);
                }
                cfg::CfgVertex::WhileHeader(v) => {
                    header_to_node.insert(v.condition.to_idx(), node);
                }
                cfg::CfgVertex::LoopEntry(v) => {
                    for &r in v.roots() {
                        header_to_node.insert(r.to_idx(), node);
                    }
                }
                _ => {}
            }
        }
    }

    let mut arg_call_map: FxHashMap<ExprIdx, FxHashSet<Name>> = FxHashMap::default();
    let mut module_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>> = FxHashMap::default();
    let mut not_undefined_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>> =
        FxHashMap::default();
    let mut names_at = |point: EvalPoint,
                        roots: &[&hir_def::body::events::EvalRoot],
                        exec: bool|
     -> (Box<[Name]>, bool, bool) {
        let mut names: FxHashSet<Name> = FxHashSet::default();
        for def in defs.writes_at_point(point) {
            if !rebinding(db, body, bindings, &defs, def).is_some_and(|r| r != Rebinding::Cannot) {
                continue;
            }
            // `reaching_defs` folds keys with `fold_lower_per_char`, which matches `NormName`.
            let folded = Name::new(def.var_name.as_str());
            names.insert(folded.clone());
            if let DefSite::MayWrite(id) = def.def_site {
                if let Some(WriteEventKind::Argument { call, .. }) = defs.write(id).map(|w| w.kind)
                {
                    arg_call_map.entry(call.to_idx()).or_default().insert(folded);
                }
            }
        }
        let mut has_module_mutating = false;
        let mut has_not_undefined_mutating = false;
        if track_mutating_calls {
            if has_module_vars {
                has_module_mutating = exec;
            }
            has_not_undefined_mutating = exec;
            let owner_node = match point {
                EvalPoint::Stmt(s) => stmt_to_node.get(&s.to_idx()).copied(),
                EvalPoint::Header(h) => header_to_node.get(&h.to_idx()).copied(),
            };
            for root in roots {
                for c in root.calls.iter() {
                    if matches!(body.expr(c.call), Expr::New { .. })
                        || is_unshadowed_guard_call(body, c.call, shadowed_guards)
                    {
                        continue;
                    }
                    if has_module_vars {
                        has_module_mutating = true;
                        if let Some(node) = owner_node {
                            module_mutating_calls.entry(node).or_default().push(c.call.to_idx());
                        }
                    }
                    if !is_pure_platform_global_call(
                        body,
                        c.call,
                        &call_bindings,
                        shadowed_pure_globals,
                    ) {
                        has_not_undefined_mutating = true;
                        if let Some(node) = owner_node {
                            not_undefined_mutating_calls
                                .entry(node)
                                .or_default()
                                .push(c.call.to_idx());
                        }
                    }
                }
            }
        }
        (
            names.into_iter().collect::<Vec<_>>().into_boxed_slice(),
            has_module_mutating,
            has_not_undefined_mutating,
        )
    };
    let mut rebound = CallRebound::default();
    for events in defs.events().stmts() {
        if dead_stmts.contains(&events.stmt.to_idx()) {
            continue;
        }
        let stmt_roots: Vec<_> =
            events.roots.iter().filter(|r| matches!(r.point, EvalPoint::Stmt(_))).collect();
        let (names, mutates_module, mutates_not_undefined) =
            names_at(EvalPoint::Stmt(events.stmt), &stmt_roots, events.execute);
        if !names.is_empty() {
            rebound.stmts.insert(events.stmt.to_idx(), names);
        }
        if mutates_module {
            rebound.module_mutating_stmts.insert(events.stmt.to_idx());
        }
        if mutates_not_undefined {
            rebound.not_undefined_mutating_stmts.insert(events.stmt.to_idx());
        }
        for root in events.roots.iter() {
            if !matches!(root.point, EvalPoint::Header(_)) {
                continue;
            }
            let (names, mutates_module, mutates_not_undefined) =
                names_at(root.point, &[root], false);
            if !names.is_empty() {
                rebound.headers.insert(root.root.to_idx(), names);
            }
            if mutates_module {
                rebound.module_mutating_headers.insert(root.root.to_idx());
            }
            if mutates_not_undefined {
                rebound.not_undefined_mutating_headers.insert(root.root.to_idx());
            }
        }
    }
    rebound.arg_calls =
        arg_call_map.into_iter().map(|(k, v)| (k, v.into_iter().collect())).collect();
    rebound.module_mutating_calls = module_mutating_calls;
    rebound.not_undefined_mutating_calls = not_undefined_mutating_calls;
    Some(rebound)
}

/// The first read of each name: a flow-insensitive bootstrap the flow state overrides.
///
/// Method parameters are seeded from `binding_types` first (and marked seen even when untyped)
/// so a later assignment in another branch cannot retroactively type an earlier untyped parameter
/// read. Plain assignment targets are skipped because a target carries no read type; the first
/// read itself IS marked seen even when typed `Unknown`.
fn build_base_types_for_body(
    db: &dyn TypeKernelDb,
    body: &Body,
    per_body_types: Option<&FxHashMap<hir_def::ExprId, TypeId>>,
    binding_types: Option<&FxHashMap<hir_def::BindingId, TypeId>>,
) -> FxHashMap<Name, TypeId> {
    let unknown = db.unknown();
    let mut base_types: FxHashMap<Name, TypeId> = FxHashMap::default();
    let mut seen: FxHashSet<Name> = FxHashSet::default();
    if let Some(binding_types) = binding_types {
        for param_id in body.params() {
            let folded = fold_name(&body.binding(param_id).name);
            seen.insert(folded.clone());
            if let Some(&tid) = binding_types.get(&param_id) {
                if tid != unknown {
                    base_types.insert(folded, tid);
                }
            }
        }
    }
    let Some(per_body) = per_body_types else {
        return base_types;
    };
    let assign_targets: FxHashSet<ExprId> = body
        .stmts_iter()
        .filter_map(|(_, stmt)| match stmt {
            Stmt::Assign { target, .. } => Some(ExprId::from_idx(*target)),
            _ => None,
        })
        .collect();
    for (expr_id, expr) in body.exprs_iter() {
        if assign_targets.contains(&expr_id) || body.is_await_expression(expr_id.to_idx()) {
            continue;
        }
        if let Expr::Path(name) = expr {
            let Some(tid) = per_body.get(&expr_id).copied() else {
                continue;
            };
            let folded = fold_name(name);
            if seen.insert(folded.clone()) && tid != unknown {
                base_types.insert(folded, tid);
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

fn narrowed_expr_type<DB: TypeKernelDb + ?Sized>(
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

fn expr_has_matching_call_before_read(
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

fn expression_holds_call_in_set(body: &Body, expr: ExprIdx, calls: &FxHashSet<ExprIdx>) -> bool {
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

fn expr_hazard_before_read(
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
fn expr_rebound_before_read(
    body: &Body,
    stmt: Option<StmtIdx>,
    root: ExprIdx,
    expr_idx: ExprIdx,
    name: &Name,
    result: &NarrowSolution,
) -> bool {
    expr_rebound_before_read_with(body, stmt, root, expr_idx, name, result, &result.rebound_calls)
}

fn expr_rebound_before_read_with(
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
/// [`NarrowExprIndex`] is available).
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
enum ExprEvent {
    /// A guard an enclosing lazy operand or ternary condition proves when this branch is reached.
    Fact(Guard, bool),
    /// A sub-expression evaluated before (or unordered with) the read that may rebind the name.
    Hazard(ExprIdx),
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

fn push_hazard(body: &Body, node: ExprIdx, events: &mut Vec<ExprEvent>) {
    if holds_call(body, node) {
        events.push(ExprEvent::Hazard(node));
    }
}

/// Walks the path from an expression root down to the read in evaluation order, emitting facts
/// from lazy `И`/`ИЛИ` left operands and ternary conditions, and hazards for sub-expressions that
/// may run before (or unordered with) the read.
fn walk_expr_to_read(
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

/// The vertex whose roots cover the expression, the statement of that vertex holding it when the
/// vertex is a basic block, and the root expression of that evaluation tree.
fn containing_vertex(
    body: &Body,
    cfg: &cfg::ControlFlowGraph,
    expr_idx: ExprIdx,
) -> Option<(cfg::NodeIndex, Option<StmtIdx>, ExprIdx)> {
    use cfg::CfgVertex;

    for (node_idx, vertex) in cfg.vertices() {
        let mut stmt = None;
        let mut matched_root = None;
        match vertex {
            CfgVertex::BasicBlock(bb) => {
                for stmt_id in bb.statements() {
                    let stmt_idx = stmt_id.to_idx();
                    if let Some(root) = stmt_root_covering_expr(body, stmt_idx, expr_idx) {
                        stmt = Some(stmt_idx);
                        matched_root = Some(root);
                        break;
                    }
                }
            }
            CfgVertex::Conditional(v) => {
                let root = v.condition.to_idx();
                if expr_covers_expr(body, root, expr_idx) {
                    matched_root = Some(root);
                }
            }
            CfgVertex::WhileHeader(v) => {
                let root = v.condition.to_idx();
                if expr_covers_expr(body, root, expr_idx) {
                    matched_root = Some(root);
                }
            }
            CfgVertex::LoopEntry(v) => {
                for root_id in v.roots() {
                    let root = root_id.to_idx();
                    if expr_covers_expr(body, root, expr_idx) {
                        matched_root = Some(root);
                        break;
                    }
                }
            }
            CfgVertex::ForHeader(_)
            | CfgVertex::ForEachHeader(_)
            | CfgVertex::Try
            | CfgVertex::PreprocCondition(_)
            | CfgVertex::Exit => {}
        }
        if let Some(root) = matched_root {
            return Some((node_idx, stmt, root));
        }
    }
    None
}

fn stmt_root_covering_expr(body: &Body, stmt_idx: StmtIdx, target: ExprIdx) -> Option<ExprIdx> {
    let mut found = None;
    for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
        if found.is_none() && expr_covers_expr(body, root, target) {
            found = Some(root);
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

/// A vertex, the statement holding the expression in a basic block, and its root expression.
type VertexSite = (cfg::NodeIndex, Option<StmtIdx>, ExprIdx);

/// Inverted [`containing_vertex`]: every expression of a body mapped to its
/// CFG vertex and evaluation root in one pass. `containing_vertex` walks all vertices per lookup,
/// which is fine for a one-off query but quadratic when a caller resolves
/// narrowed types for every path expression of a body (semantic
/// highlighting).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NarrowExprIndex {
    expr_to_vertex: FxHashMap<ExprIdx, VertexSite>,
}

impl NarrowExprIndex {
    pub(crate) fn heap_bytes(&self) -> usize {
        stdx::heap::map_table_bytes::<ExprIdx, VertexSite>(self.expr_to_vertex.len())
    }
    /// First vertex in `cfg.vertices()` order whose roots cover the
    /// expression — the same winner `containing_vertex` picks.
    pub fn build(body: &Body, cfg: &cfg::ControlFlowGraph) -> Self {
        use cfg::CfgVertex;

        let mut expr_to_vertex = FxHashMap::default();
        for (node_idx, vertex) in cfg.vertices() {
            let mut add_tree = |root: ExprIdx| {
                collect_expr_tree(body, root, (node_idx, None, root), &mut expr_to_vertex);
            };
            match vertex {
                CfgVertex::BasicBlock(bb) => {
                    for stmt_id in bb.statements() {
                        let stmt_idx = stmt_id.to_idx();
                        for_each_stmt_expr_root(body, stmt_idx, &mut |root| {
                            collect_expr_tree(
                                body,
                                root,
                                (node_idx, Some(stmt_idx), root),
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
        Self { expr_to_vertex }
    }

    pub fn vertex_of(&self, expr: ExprIdx) -> Option<cfg::NodeIndex> {
        self.expr_to_vertex.get(&expr).map(|(node, _, _)| *node)
    }

    fn site_of(&self, expr: ExprIdx) -> Option<VertexSite> {
        self.expr_to_vertex.get(&expr).copied()
    }

    /// Whether `expr_idx` sits in a CFG vertex proven unreachable in every compilation class.
    pub(crate) fn is_unreachable(&self, result: &NarrowSolution, expr_idx: ExprIdx) -> bool {
        let Some((node, _, _)) = self.site_of(expr_idx) else {
            return false;
        };
        result.result.block_in(node).is_some_and(|state| state.unreachable)
    }

    /// Whether `expr_idx` reads a value whose flow-insensitive `base` and unnarrowed flow arms
    /// (`Opaque`/`Base`) are exclusively `Неопределено`, while every executable path to this
    /// point proved `name <> Неопределено` since the last possible write/rebind.
    pub(crate) fn is_undefined_guard_exhausted(
        &self,
        db: &dyn TypeKernelDb,
        result: &NarrowSolution,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        base: TypeId,
    ) -> bool {
        let base_arms = arm_set_from_type_id(db, base);
        if base_arms.is_empty() || !ty_difference(db, &base_arms, db.undefined()).is_empty() {
            return false;
        }
        let Some((node, stmt, root)) = self.site_of(expr_idx) else {
            return false;
        };
        if !result.is_not_undefined_at(node, stmt, root, name) {
            return false;
        }
        let lone_undefined_flow = matches!(
            result.get_value_at(node, stmt, root, name),
            Some(NarrowValue::Opaque(arms) | NarrowValue::Base(arms))
                if !arms.is_empty() && ty_difference(db, arms, db.undefined()).is_empty()
        );
        if !lone_undefined_flow {
            return false;
        }
        if expr_rebound_before_read_with(
            body,
            stmt,
            root,
            expr_idx,
            name,
            result,
            &result.arg_rebound_calls,
        ) {
            return false;
        }
        let folded = fold_name(name);
        let is_by_ref = result.by_ref_params.contains(&folded);
        let is_own_module = result.own_module_vars.contains(&folded);
        let is_call_mutable_module = result.call_mutable_module_vars.contains(&folded);
        if (is_by_ref || is_call_mutable_module)
            && !result.not_undefined_mutating_calls.is_empty()
            && expr_hazard_before_read(
                body,
                stmt,
                root,
                expr_idx,
                name,
                &result.shadowed_guards,
                &|node| {
                    expression_holds_call_in_set(body, node, &result.not_undefined_mutating_calls)
                },
            )
        {
            return false;
        }
        if is_by_ref || is_own_module {
            if result.by_ref_params.iter().any(|alias| {
                alias != &folded
                    && expr_rebound_before_read_with(
                        body,
                        stmt,
                        root,
                        expr_idx,
                        alias,
                        result,
                        &result.arg_rebound_calls,
                    )
            }) {
                return false;
            }
            if is_by_ref
                && result.own_module_vars.iter().any(|alias| {
                    alias != &folded
                        && expr_rebound_before_read_with(
                            body,
                            stmt,
                            root,
                            expr_idx,
                            alias,
                            result,
                            &result.arg_rebound_calls,
                        )
                })
            {
                return false;
            }
        }
        true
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
        let (node, stmt, root) = self.site_of(expr_idx)?;
        let arms = result.get_arms_at(node, stmt, root, name)?;
        if expr_rebound_before_read(body, stmt, root, expr_idx, name, result) {
            return None;
        }
        narrowed_expr_type(db, body, expr_idx, arms)
    }

    /// Indexed equivalent of [`refine_by_expr_guards`].
    #[allow(
        clippy::too_many_arguments,
        reason = "the caller supplies flow/base types and the two predicates directly"
    )]
    pub(crate) fn refine_by_expr_guards(
        &self,
        db: &dyn TypeKernelDb,
        body: &Body,
        expr_idx: ExprIdx,
        name: &Name,
        flow_ty: TypeId,
        raw_base: TypeId,
        may_have_been_rebound: &mut dyn FnMut(&Name, ExprIdx) -> bool,
        guard_shadowed: &mut dyn FnMut(&Name) -> bool,
    ) -> TypeId {
        let root = self
            .site_of(expr_idx)
            .map(|(_, _, root)| root)
            .unwrap_or_else(|| containing_expr_root(body, expr_idx));
        refine_by_expr_guards(
            db,
            body,
            root,
            expr_idx,
            name,
            flow_ty,
            raw_base,
            may_have_been_rebound,
            guard_shadowed,
        )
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
