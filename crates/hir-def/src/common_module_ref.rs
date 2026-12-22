//! Syntactic resolution of `Переменная = ОбщегоНазначения[Клиент].ОбщийМодуль("Имя")`
//! and of its English spellings, `Variable = Common[Use][Client].CommonModule("Name")`.
//!
//! The call graph (`call_graph`) and type inference (`hir-ty`) both need to attribute
//! `Переменная.Метод(...)` to the common module the variable was bound to. That binding
//! is decidable purely syntactically (a string literal plus the assignment target), with
//! no type information, so it lives here once and is consumed by both — avoiding the
//! parallel resolvers that drift apart.

use cfg_types::{ExprId, IdConversion};
use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use crate::{
    body::Body,
    execution_env::EnvFlags,
    hir::{Expr, ExprIdx, Literal, Stmt, StmtIdx},
    name::Name,
    preproc_condition::{PreprocCondition, PreprocSymbol},
};

const MOBILE_RUNTIMES: [(u8, PreprocSymbol); 3] = [
    (1 << 0, PreprocSymbol::MobileAppClient),
    (1 << 1, PreprocSymbol::MobileAppServer),
    (1 << 2, PreprocSymbol::MobileStandaloneServer),
];
const MOBILE_ALL: u8 = 0b111;

/// Whether `module.method` is the library call that returns a common module by its name.
///
/// The library ships in Russian and English script variants; each pairs its own module name
/// with its own function name, so the two are matched together rather than as a cross product.
/// Older English БСП configurations spell the module `CommonUse` / `CommonUseClient`, while
/// newer ones spell it `Common` / `CommonClient`. This is configuration code, not a platform
/// member, so no bilingual platform table covers it.
pub fn is_common_module_accessor_call(module: &Name, method: &Name) -> bool {
    match method.as_str().fold_lower().as_str() {
        "общиймодуль" => matches!(
            module.as_str().fold_lower().as_str(),
            "общегоназначения" | "общегоназначенияклиент"
        ),
        "commonmodule" => matches!(
            module.as_str().fold_lower().as_str(),
            "common" | "commonclient" | "commonuse" | "commonuseclient"
        ),
        _ => false,
    }
}

/// Set of modelled 1C compilation environments (`(EnvFlags, server_mode)` plus mobile runtimes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct EnvScope {
    server_true: EnvFlags,
    server_false: EnvFlags,
    mobile: u8,
}

impl Default for EnvScope {
    fn default() -> Self {
        Self::empty()
    }
}

impl EnvScope {
    pub(crate) const fn all() -> Self {
        Self { server_true: EnvFlags::ALL, server_false: EnvFlags::ALL, mobile: MOBILE_ALL }
    }

    pub(crate) const fn empty() -> Self {
        Self { server_true: EnvFlags::EMPTY, server_false: EnvFlags::EMPTY, mobile: 0 }
    }

    pub(crate) fn is_dead(self) -> bool {
        self.server_true.is_empty() && self.server_false.is_empty() && self.mobile == 0
    }

    pub(crate) fn union(self, other: Self) -> Self {
        Self {
            server_true: self.server_true | other.server_true,
            server_false: self.server_false | other.server_false,
            mobile: self.mobile | other.mobile,
        }
    }

    pub(crate) fn intersect(self, other: Self) -> Self {
        Self {
            server_true: self.server_true & other.server_true,
            server_false: self.server_false & other.server_false,
            mobile: self.mobile & other.mobile,
        }
    }

    pub(crate) fn without(self, other: Self) -> Self {
        Self {
            server_true: self.server_true.without(other.server_true),
            server_false: self.server_false.without(other.server_false),
            mobile: self.mobile & !other.mobile,
        }
    }

    /// Split the environments that may take a branch guarded by `cond` out of `self`,
    /// leaving the environments that may continue to subsequent `#ИначеЕсли`/`#Иначе` arms.
    pub(crate) fn take_branch(&mut self, cond: &PreprocCondition) -> Self {
        let server_true = cond.possible_branch_in_mode(&mut self.server_true, true);
        let server_false = cond.possible_branch_in_mode(&mut self.server_false, false);
        let mobile = narrow_mobile(cond, &mut self.mobile);
        Self { server_true, server_false, mobile }
    }

    pub(crate) fn may_overlap(self, other: Self) -> bool {
        match (self.is_dead(), other.is_dead()) {
            (true, true) => true,
            (true, false) | (false, true) => false,
            (false, false) => {
                self.server_true.intersects(other.server_true)
                    || self.server_false.intersects(other.server_false)
                    || (self.mobile & other.mobile) != 0
            }
        }
    }
}

fn is_scope_modelled(cond: &PreprocCondition) -> bool {
    match cond {
        PreprocCondition::Symbol(sym) => !matches!(sym, PreprocSymbol::Unrecognized),
        PreprocCondition::Not(inner) => is_scope_modelled(inner),
        PreprocCondition::And(lhs, rhs) | PreprocCondition::Or(lhs, rhs) => {
            is_scope_modelled(lhs) && is_scope_modelled(rhs)
        }
        PreprocCondition::Unknown => false,
    }
}

/// Compile-time environment slice of a statement inside nested `#Если` directives.
///
/// Fully modelled directives (`Сервер`, `Клиент`, `ТонкийКлиент`, mobile runtimes, `#Иначе`)
/// partition [`EnvScope`] into disjoint bitmasks, so sibling arms are distinguished by `env`
/// alone and separate directives with the same condition collapse to one key. Only
/// unmodelled directives (unrecognized symbols or malformed `#Если`) record their
/// `(preproc_stmt, branch_index)` gate in `unmodelled_branches`.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PreprocScope {
    env: EnvScope,
    unmodelled_branches: Vec<(StmtIdx, usize)>,
}

impl PreprocScope {
    fn from_env(env: EnvScope) -> Self {
        Self { env, unmodelled_branches: Vec::new() }
    }

    fn with_env(&self, env: EnvScope) -> Self {
        Self { env, unmodelled_branches: self.unmodelled_branches.clone() }
    }

    fn with_branch(&self, stmt: StmtIdx, branch: usize, env: EnvScope, modelled: bool) -> Self {
        let mut unmodelled_branches = self.unmodelled_branches.clone();
        if !modelled {
            unmodelled_branches.push((stmt, branch));
        }
        Self { env, unmodelled_branches }
    }

    fn may_overlap(&self, other: &Self) -> bool {
        for &(stmt, branch) in &self.unmodelled_branches {
            if other
                .unmodelled_branches
                .iter()
                .any(|&(o_stmt, o_branch)| o_stmt == stmt && o_branch != branch)
            {
                return false;
            }
        }
        self.env.may_overlap(other.env)
    }

    /// Whether every unmodelled `#Если` gate active on `self` is also active on `use_scope`.
    fn unmodelled_gates_satisfied_by(&self, use_scope: &Self) -> bool {
        self.unmodelled_branches.iter().all(|b| use_scope.unmodelled_branches.contains(b))
    }
}

fn narrow_mobile(cond: &PreprocCondition, remaining: &mut u8) -> u8 {
    let mut mask = 0;
    for (bit, runtime) in MOBILE_RUNTIMES {
        if (*remaining & bit) == 0 {
            continue;
        }
        match cond.eval_mobile_app(runtime) {
            Some(true) => {
                mask |= bit;
                *remaining &= !bit;
            }
            Some(false) => {}
            None => mask |= bit,
        }
    }
    mask
}

/// Base `Expr::Path` of an assignment target: either the target itself (`X = …`) or the
/// root of an `Index` chain (`X[i][j] = …`), matching `hir-ty::assignment_target_base`.
fn assignment_target_base(body: &Body, mut target: ExprIdx) -> Option<(bool, &Name)> {
    let mut indexed = false;
    loop {
        match body.expr_idx(target) {
            Expr::Path(name) => return Some((indexed, name)),
            Expr::Index { base, .. } => {
                indexed = true;
                target = *base;
            }
            _ => return None,
        }
    }
}

/// If `value` is `<ОбщегоНазначения|ОбщегоНазначенияКлиент>.ОбщийМодуль("Имя")` or
/// `<Common|CommonClient|CommonUse|CommonUseClient>.CommonModule("Name")` with a single
/// plain (non-dotted, non-empty) string-literal argument, return that common-module name.
/// The dotted form `ОбщийМодуль("Справочники.Имя")` (a manager module) is intentionally
/// rejected, as are expressions split across `#Если` directives (`is_torn_expression`).
///
/// This matches the call syntax alone; local/module shadowing of the owner name is enforced
/// by [`common_module_var_bindings`] and [`CommonModuleBindings::for_body`].
pub fn common_module_call_target(body: &Body, value: ExprIdx) -> Option<Name> {
    let (_, target) = common_module_call_owner_and_target(body, value)?;
    Some(target)
}

fn common_module_call_owner_and_target(body: &Body, value: ExprIdx) -> Option<(&Name, Name)> {
    if body.is_torn_expression(ExprId::from_idx(value)) || body.is_await_expression(value) {
        return None;
    }
    let Expr::Call { callee, args } = body.expr_idx(value) else {
        return None;
    };
    let [first_arg] = args.as_ref() else {
        return None;
    };
    if body.is_torn_expression(ExprId::from_idx(*callee))
        || body.is_torn_expression(ExprId::from_idx(*first_arg))
        || body.is_await_expression(*callee)
        || body.is_await_expression(*first_arg)
    {
        return None;
    }
    let Expr::Field { base, field } = body.expr_idx(*callee) else {
        return None;
    };
    if body.is_torn_expression(ExprId::from_idx(*base)) || body.is_await_expression(*base) {
        return None;
    }
    let Expr::Path(base_name) = body.expr_idx(*base) else {
        return None;
    };
    if !is_common_module_accessor_call(base_name, field) {
        return None;
    }
    let Expr::Literal(Literal::String(name_lit)) = body.expr_idx(*first_arg) else {
        return None;
    };
    if name_lit.is_empty() || name_lit.contains('.') {
        return None;
    }
    Some((base_name, Name::new(name_lit)))
}

/// Recursive prefix-trie shadow accumulator for one identifier.
///
/// Modelled scopes (empty `unmodelled_branches`) fold into the root node's `direct`
/// [`EnvScope`] bitmask (O(1) insert and lookup). Unmodelled `#Если` paths descend
/// through `children` keyed by `(StmtIdx, branch)` at each nesting depth. Because AST
/// `#Если` blocks are strictly nested, shadows in any other child `StmtIdx != stmt` at
/// level `i` lie in a disjoint subtree and cannot conflict on `(stmt, branch)` or below,
/// so they fold in O(1) via `children_once`/`children_twice` at every depth — giving
/// O(nesting depth) insert and lookup with no quadratic scan across sibling directives.
#[derive(Default)]
struct UnmodelledShadowNode {
    direct: EnvScope,
    children: FxHashMap<StmtIdx, UnmodelledStmtChildren>,
    children_once: EnvScope,
    children_twice: EnvScope,
}

#[derive(Default)]
struct UnmodelledStmtChildren {
    total_env: EnvScope,
    branches: FxHashMap<usize, UnmodelledShadowNode>,
}

impl UnmodelledShadowNode {
    fn insert(&mut self, path: &[(StmtIdx, usize)], env: EnvScope) {
        let Some((&(stmt, branch), rest)) = path.split_first() else {
            self.direct = self.direct.union(env);
            return;
        };
        let child = self.children.entry(stmt).or_default();
        let new_bits = env.without(child.total_env);
        if !new_bits.is_dead() {
            self.children_twice = self.children_twice.union(self.children_once.intersect(new_bits));
            self.children_once = self.children_once.union(new_bits);
            child.total_env = child.total_env.union(new_bits);
        }
        child.branches.entry(branch).or_default().insert(rest, env);
    }

    fn shadowed_env_at(&self, path: &[(StmtIdx, usize)]) -> EnvScope {
        let mut out = self.direct;
        let Some((&(stmt, branch), rest)) = path.split_first() else {
            return out.union(self.children_once);
        };
        if let Some(child) = self.children.get(&stmt) {
            out = out.union(self.children_twice).union(self.children_once.without(child.total_env));
            if let Some(same_branch) = child.branches.get(&branch) {
                out = out.union(same_branch.shadowed_env_at(rest));
            }
        } else {
            out = out.union(self.children_once);
        }
        out
    }
}

#[derive(Default)]
struct LocalShadowSet {
    root: UnmodelledShadowNode,
}

impl LocalShadowSet {
    fn insert(&mut self, scope: PreprocScope) {
        if scope.env.is_dead() {
            return;
        }
        self.root.insert(&scope.unmodelled_branches, scope.env);
    }

    /// Subset of `scope.env` shadowed by any local binding that can overlap `scope`.
    fn shadowed_env_at(&self, scope: &PreprocScope) -> EnvScope {
        if scope.env.is_dead() {
            return EnvScope::empty();
        }
        self.root.shadowed_env_at(&scope.unmodelled_branches).intersect(scope.env)
    }
}

struct BodyScan<'a> {
    has_preproc: bool,
    local_shadows: FxHashMap<NormName, LocalShadowSet>,
    loop_vars: FxHashSet<NormName>,
    assigns: Vec<(bool, &'a Name, ExprIdx, PreprocScope)>,
    expr_scopes: FxHashMap<ExprIdx, PreprocScope>,
}

fn record_expr_scopes(
    body: &Body,
    expr_idx: ExprIdx,
    scope: &PreprocScope,
    out: &mut FxHashMap<ExprIdx, PreprocScope>,
) {
    out.insert(expr_idx, scope.clone());
    crate::body::events::for_each_expr_child(body, expr_idx, &mut |child| {
        record_expr_scopes(body, child, scope, out);
    });
}

fn scan_stmts<'a>(
    body: &'a Body,
    stmts: &[StmtIdx],
    scope: &PreprocScope,
    in_preproc: bool,
    record_exprs: bool,
    scan: &mut BodyScan<'a>,
) {
    let record = |expr_idx: ExprIdx, out: &mut FxHashMap<ExprIdx, PreprocScope>| {
        if record_exprs && in_preproc {
            record_expr_scopes(body, expr_idx, scope, out);
        }
    };
    for &stmt_idx in stmts {
        match body.stmt_idx(stmt_idx) {
            Stmt::Expr(expr) | Stmt::Execute { expr } => {
                record(*expr, &mut scan.expr_scopes);
            }
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let key = NormName::intern(body.binding_idx(binding).name.as_str());
                    scan.local_shadows.entry(key).or_default().insert(scope.clone());
                }
            }
            Stmt::Assign { target, value } => {
                record(*target, &mut scan.expr_scopes);
                record(*value, &mut scan.expr_scopes);
                if let Some((indexed, name)) = assignment_target_base(body, *target) {
                    let key = NormName::intern(name.as_str());
                    scan.local_shadows.entry(key).or_default().insert(scope.clone());
                    scan.assigns.push((indexed, name, *value, scope.clone()));
                }
            }
            Stmt::If(if_stmt) => {
                record(if_stmt.condition, &mut scan.expr_scopes);
                scan_stmts(body, &if_stmt.then_branch, scope, in_preproc, record_exprs, scan);
                for (cond, branch) in if_stmt.elsif_branches.iter() {
                    record(*cond, &mut scan.expr_scopes);
                    scan_stmts(body, branch, scope, in_preproc, record_exprs, scan);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    scan_stmts(body, branch, scope, in_preproc, record_exprs, scan);
                }
            }
            Stmt::PreprocIf(preproc) => {
                scan.has_preproc = true;
                let mut rem = scope.env;
                let then_modelled = is_scope_modelled(&preproc.condition);
                let mut all_prior_modelled = then_modelled;

                let then_env = rem.take_branch(&preproc.condition);
                let then_scope = scope.with_branch(stmt_idx, 0, then_env, then_modelled);
                scan_stmts(body, &preproc.then_branch, &then_scope, true, record_exprs, scan);

                for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    let (elsif_env, branch_modelled) = match preproc.elsif_conditions.get(idx) {
                        Some(cond) => {
                            let m = is_scope_modelled(cond);
                            all_prior_modelled &= m;
                            (rem.take_branch(cond), all_prior_modelled)
                        }
                        None => {
                            all_prior_modelled = false;
                            (rem, false)
                        }
                    };
                    let elsif_scope =
                        scope.with_branch(stmt_idx, idx + 1, elsif_env, branch_modelled);
                    scan_stmts(body, branch, &elsif_scope, true, record_exprs, scan);
                }

                if let Some(branch) = &preproc.else_branch {
                    let else_idx = preproc.elsif_branches.len() + 1;
                    let else_scope = scope.with_branch(stmt_idx, else_idx, rem, all_prior_modelled);
                    scan_stmts(body, branch, &else_scope, true, record_exprs, scan);
                }
            }
            Stmt::While { condition, body: loop_body } => {
                record(*condition, &mut scan.expr_scopes);
                scan_stmts(body, loop_body, scope, in_preproc, record_exprs, scan);
            }
            Stmt::For { var, from, to, body: loop_body } => {
                record(*from, &mut scan.expr_scopes);
                record(*to, &mut scan.expr_scopes);
                let key = NormName::intern(body.binding_idx(*var).name.as_str());
                scan.loop_vars.insert(key);
                scan.local_shadows.entry(key).or_default().insert(scope.clone());
                scan_stmts(body, loop_body, scope, in_preproc, record_exprs, scan);
            }
            Stmt::ForEach { var, collection, body: loop_body } => {
                record(*collection, &mut scan.expr_scopes);
                let key = NormName::intern(body.binding_idx(*var).name.as_str());
                scan.loop_vars.insert(key);
                scan.local_shadows.entry(key).or_default().insert(scope.clone());
                scan_stmts(body, loop_body, scope, in_preproc, record_exprs, scan);
            }
            Stmt::Try { body: try_body, except } => {
                scan_stmts(body, try_body, scope, in_preproc, record_exprs, scan);
                scan_stmts(body, except, scope, in_preproc, record_exprs, scan);
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    record(*expr, &mut scan.expr_scopes);
                }
            }
            Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                record(*event, &mut scan.expr_scopes);
                record(*handler, &mut scan.expr_scopes);
            }
            Stmt::Break | Stmt::Continue | Stmt::Goto(_) | Stmt::Label(_) => {}
        }
    }
}

/// Map from unique [`PreprocScope`] to folded assignment target (`None` = poisoned).
/// Keying by `(EnvScope, unmodelled_branches)` collapses repeated assignments across
/// identical directives in O(1) amortized time.
type ScopedAssignMap = FxHashMap<PreprocScope, Option<(Name, NormName)>>;

fn insert_scoped_assign(assigns: &mut ScopedAssignMap, scope: PreprocScope, target: Option<Name>) {
    let folded = target.map(|m| {
        let key = NormName::intern(m.as_str());
        (m, key)
    });
    match assigns.entry(scope) {
        std::collections::hash_map::Entry::Vacant(vacant) => {
            vacant.insert(folded);
        }
        std::collections::hash_map::Entry::Occupied(mut occupied) => {
            match (occupied.get(), folded) {
                (None, _) => {}
                (_, None) => {
                    occupied.insert(None);
                }
                (Some((_, prev_key)), Some((_, next_key))) if *prev_key == next_key => {}
                (Some(_), Some(_)) => {
                    occupied.insert(None);
                }
            }
        }
    }
}

fn resolve_in_scope<'a>(
    assigns: &'a ScopedAssignMap,
    use_scope: &PreprocScope,
) -> Option<&'a Name> {
    if use_scope.env.is_dead() {
        return None;
    }

    let mut bound: Option<(&Name, NormName)> = None;
    let mut covered_st = EnvFlags::EMPTY;
    let mut covered_sf = EnvFlags::EMPTY;
    let mut covered_mob: u8 = 0;

    for (assign_scope, target) in assigns {
        if !assign_scope.may_overlap(use_scope) {
            continue;
        }
        let &(ref module, key) = target.as_ref()?;
        match bound {
            None => bound = Some((module, key)),
            Some((_, prev_key)) if prev_key == key => {}
            Some(_) => return None,
        }
        if assign_scope.unmodelled_gates_satisfied_by(use_scope) {
            covered_st = covered_st | assign_scope.env.server_true;
            covered_sf = covered_sf | assign_scope.env.server_false;
            covered_mob |= assign_scope.env.mobile;
        }
    }

    let (module, _) = bound?;
    let covered = use_scope.env.server_true.without(covered_st).is_empty()
        && use_scope.env.server_false.without(covered_sf).is_empty()
        && (use_scope.env.mobile & !covered_mob) == 0;
    covered.then_some(module)
}

/// Forward definite-assignment check for expressions reading a module-level `Перем`.
///
/// Unlike a body-local variable, a module-level `Перем` can hold an incoming value from
/// module code or another method. A receiver read of such a variable is therefore attributed
/// to the body's binding only when an assignment to it definitely ran earlier along the
/// current straight-line path (including inside a single `#Если`/`Если`/`Попытка`/loop arm)
/// without any intervening call, `Await`, alias write (`ThisObject.M = …`, by-ref parameter
/// write), torn preprocessor expression, control-flow join/label, or `Execute`.
fn collect_definitely_assigned_module_var_exprs(
    body: &Body,
    stmts: &[StmtIdx],
    module_vars: &FxHashSet<NormName>,
    by_ref_params: &FxHashSet<NormName>,
    assigned: &mut FxHashSet<NormName>,
    out: &mut FxHashSet<ExprIdx>,
) {
    fn walk_expr(
        body: &Body,
        expr_idx: ExprIdx,
        assigned: &mut FxHashSet<NormName>,
        out: &mut FxHashSet<ExprIdx>,
    ) {
        if body.is_torn_expression(ExprId::from_idx(expr_idx)) {
            // Discarded `#Если` branch of a torn expression may contain calls or writes.
            assigned.clear();
            return;
        }
        match body.expr_idx(expr_idx) {
            Expr::Call { callee, args } => {
                // 1C evaluates the receiver before arguments.
                if !body.is_await_expression(*callee) {
                    if let Expr::Field { base, .. } = body.expr_idx(*callee) {
                        if !body.is_await_expression(*base) {
                            if let Expr::Path(name) = body.expr_idx(*base) {
                                if assigned.contains(&NormName::intern(name.as_str())) {
                                    out.insert(*base);
                                }
                            } else {
                                walk_expr(body, *base, assigned, out);
                            }
                        } else {
                            walk_expr(body, *base, assigned, out);
                        }
                    } else {
                        walk_expr(body, *callee, assigned, out);
                    }
                } else {
                    walk_expr(body, *callee, assigned, out);
                }
                for &arg in args.iter() {
                    walk_expr(body, arg, assigned, out);
                }
                // The call itself may mutate any module variable via re-entrant or sibling calls.
                assigned.clear();
            }
            Expr::MethodCall { receiver, args, .. } => {
                walk_expr(body, *receiver, assigned, out);
                for &arg in args.iter() {
                    walk_expr(body, arg, assigned, out);
                }
                assigned.clear();
            }
            Expr::New { args, .. } => {
                for &arg in args.iter() {
                    walk_expr(body, arg, assigned, out);
                }
                assigned.clear();
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                walk_expr(body, *condition, assigned, out);
                let mut then_assigned = assigned.clone();
                walk_expr(body, *then_expr, &mut then_assigned, out);
                let mut else_assigned = assigned.clone();
                walk_expr(body, *else_expr, &mut else_assigned, out);
                assigned.retain(|k| then_assigned.contains(k) && else_assigned.contains(k));
            }
            Expr::Await { expr } => {
                walk_expr(body, *expr, assigned, out);
                assigned.clear();
            }
            _ => {
                crate::body::events::for_each_expr_child(body, expr_idx, &mut |child| {
                    walk_expr(body, child, assigned, out);
                });
            }
        }
        if body.is_await_expression(expr_idx) {
            // `Await` suspends the async method; another method on the same module
            // instance may overwrite any module-level `Перем` before resumption.
            assigned.clear();
        }
    }

    for &stmt_idx in stmts {
        match body.stmt_idx(stmt_idx) {
            Stmt::Assign { target, value } => {
                // 1C evaluates the assignment target before the right-hand value.
                walk_expr(body, *target, assigned, out);
                walk_expr(body, *value, assigned, out);
                if body.is_torn_expression(ExprId::from_idx(*target))
                    || body.is_torn_expression(ExprId::from_idx(*value))
                {
                    assigned.clear();
                    continue;
                }
                match body.expr_idx(*target) {
                    Expr::Path(name) => {
                        let key = NormName::intern(name.as_str());
                        if by_ref_params.contains(&key) {
                            // A by-ref parameter can alias any module-level `Перем`.
                            assigned.clear();
                        } else if module_vars.contains(&key) {
                            assigned.insert(key);
                        }
                    }
                    _ => {
                        // A field/index write (`ThisObject.M = …`, `Alias.M = …`) can overwrite
                        // an exported module variable without naming it directly.
                        assigned.clear();
                    }
                }
            }
            Stmt::Expr(expr) => {
                walk_expr(body, *expr, assigned, out);
            }
            Stmt::If(if_stmt) => {
                walk_expr(body, if_stmt.condition, assigned, out);
                let mut then_assigned = assigned.clone();
                collect_definitely_assigned_module_var_exprs(
                    body,
                    &if_stmt.then_branch,
                    module_vars,
                    by_ref_params,
                    &mut then_assigned,
                    out,
                );
                for (cond, branch) in if_stmt.elsif_branches.iter() {
                    walk_expr(body, *cond, assigned, out);
                    let mut branch_assigned = assigned.clone();
                    collect_definitely_assigned_module_var_exprs(
                        body,
                        branch,
                        module_vars,
                        by_ref_params,
                        &mut branch_assigned,
                        out,
                    );
                }
                if let Some(branch) = &if_stmt.else_branch {
                    let mut else_assigned = assigned.clone();
                    collect_definitely_assigned_module_var_exprs(
                        body,
                        branch,
                        module_vars,
                        by_ref_params,
                        &mut else_assigned,
                        out,
                    );
                }
                assigned.clear();
            }
            Stmt::PreprocIf(preproc) => {
                for branch in preproc.branches() {
                    let mut branch_assigned = assigned.clone();
                    collect_definitely_assigned_module_var_exprs(
                        body,
                        branch.stmts,
                        module_vars,
                        by_ref_params,
                        &mut branch_assigned,
                        out,
                    );
                }
                assigned.clear();
            }
            Stmt::Try { body: try_body, except } => {
                let mut try_assigned = assigned.clone();
                collect_definitely_assigned_module_var_exprs(
                    body,
                    try_body,
                    module_vars,
                    by_ref_params,
                    &mut try_assigned,
                    out,
                );
                let mut except_assigned = FxHashSet::default();
                collect_definitely_assigned_module_var_exprs(
                    body,
                    except,
                    module_vars,
                    by_ref_params,
                    &mut except_assigned,
                    out,
                );
                assigned.clear();
            }
            Stmt::While { body: loop_body, .. }
            | Stmt::For { body: loop_body, .. }
            | Stmt::ForEach { body: loop_body, .. } => {
                // Prior iterations may have mutated module vars; start each loop body clean.
                let mut loop_assigned = FxHashSet::default();
                collect_definitely_assigned_module_var_exprs(
                    body,
                    loop_body,
                    module_vars,
                    by_ref_params,
                    &mut loop_assigned,
                    out,
                );
                assigned.clear();
            }
            Stmt::Return { value } | Stmt::Raise { value } => {
                if let Some(expr) = value {
                    walk_expr(body, *expr, assigned, out);
                }
                assigned.clear();
            }
            Stmt::VarDecl { .. } => {}
            Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_)
            | Stmt::Execute { .. }
            | Stmt::AddHandler { .. }
            | Stmt::RemoveHandler { .. } => {
                assigned.clear();
            }
        }
    }
}

enum BindingsStorage {
    /// Body has no `#Если` directives: every read executes across all of `method_env`, so a
    /// single O(1) lookup suffices (an owner shadowed in any overlapping environment poisons
    /// the whole `method_env` because reads cannot be restricted to the unshadowed slice).
    Flat { base_scope: PreprocScope, map: FxHashMap<NormName, Name> },
    /// Body has `#Если` directives: branch-scoped resolution with O(1) per-scope folding.
    Scoped {
        base_scope: PreprocScope,
        entries: FxHashMap<NormName, ScopedAssignMap>,
        expr_scopes: FxHashMap<ExprIdx, PreprocScope>,
    },
}

/// Preprocessor-aware common-module variable bindings for one body.
///
/// Consumed by `call_graph` so a binding made inside one `#Если` branch applies only to
/// receivers compiled under that branch, never replacing a direct module call in a sibling
/// or outer branch.
pub(crate) struct CommonModuleBindings {
    storage: BindingsStorage,
    /// Module-level `Перем` names assigned in this body (within an environment overlapping
    /// their declaration). Any read of such a name resolves only if the expression is in
    /// `assigned_module_var_exprs`.
    active_module_vars: FxHashSet<NormName>,
    assigned_module_var_exprs: FxHashSet<ExprIdx>,
}

impl CommonModuleBindings {
    pub(crate) fn for_body(
        body: &Body,
        method_env: EnvScope,
        module_var_scopes: &FxHashMap<NormName, EnvScope>,
    ) -> Self {
        Self::build(body, method_env, module_var_scopes, true)
    }

    fn build(
        body: &Body,
        method_env: EnvScope,
        module_var_scopes: &FxHashMap<NormName, EnvScope>,
        record_exprs: bool,
    ) -> Self {
        let base_scope = PreprocScope::from_env(method_env);
        let mut scan = BodyScan {
            has_preproc: false,
            local_shadows: FxHashMap::default(),
            loop_vars: FxHashSet::default(),
            assigns: Vec::new(),
            expr_scopes: FxHashMap::default(),
        };
        scan_stmts(body, body.body_stmts_typed(), &base_scope, false, record_exprs, &mut scan);

        let mut param_shadows: FxHashSet<NormName> = FxHashSet::default();
        let mut by_ref_params: FxHashSet<NormName> = FxHashSet::default();
        for param in body.params() {
            let binding = body.binding(param);
            let key = NormName::intern(binding.name.as_str());
            param_shadows.insert(key);
            if !binding.is_val {
                by_ref_params.insert(key);
            }
        }

        let mut excluded: FxHashSet<NormName> = param_shadows.clone();
        excluded.extend(scan.loop_vars.iter().copied());

        // Exact subset of `scope.env` where `owner` is shadowed (whether by a parameter, a
        // module-level `Перем`, or a local binding — including under an unmodelled `#Если`,
        // whose outer modelled `s.env` still bounds the environments it can reach).
        let owner_shadow_env = |owner: &Name, scope: &PreprocScope| -> EnvScope {
            let key = NormName::intern(owner.as_str());
            if param_shadows.contains(&key) {
                return scope.env;
            }
            let mut shadowed = EnvScope::empty();
            if let Some(&var_env) = module_var_scopes.get(&key) {
                if var_env.may_overlap(scope.env) {
                    shadowed = shadowed.union(var_env);
                }
            }
            if let Some(local_set) = scan.local_shadows.get(&key) {
                shadowed = shadowed.union(local_set.shadowed_env_at(scope));
            }
            shadowed
        };

        // Track any module-level `Перем` name that appears as LHS in this body so reads
        // always require definite straight-line assignment (even inside an `#Если` branch
        // disjoint from the declaration's own `#Если`).
        let mut active_module_vars: FxHashSet<NormName> = FxHashSet::default();
        if !module_var_scopes.is_empty() {
            for (_, var, _, _) in &scan.assigns {
                let key = NormName::intern(var.as_str());
                if module_var_scopes.contains_key(&key) {
                    active_module_vars.insert(key);
                }
            }
        }
        let mut assigned_module_var_exprs: FxHashSet<ExprIdx> = FxHashSet::default();
        if record_exprs && !active_module_vars.is_empty() {
            let mut assigned = FxHashSet::default();
            collect_definitely_assigned_module_var_exprs(
                body,
                body.body_stmts_typed(),
                &active_module_vars,
                &by_ref_params,
                &mut assigned,
                &mut assigned_module_var_exprs,
            );
        }

        if !scan.has_preproc {
            enum FlatBinding {
                Module(Name, NormName),
                Poisoned,
            }
            let mut acc: FxHashMap<NormName, FlatBinding> = FxHashMap::default();
            for (indexed, var, value, scope) in scan.assigns {
                let key = NormName::intern(var.as_str());
                if excluded.contains(&key) {
                    continue;
                }
                let resolved = if indexed {
                    None
                } else {
                    common_module_call_owner_and_target(body, value).and_then(|(owner, target)| {
                        let shadowed = owner_shadow_env(owner, &scope);
                        (!shadowed.may_overlap(scope.env)).then_some(target)
                    })
                };
                match (acc.get(&key), resolved) {
                    (Some(FlatBinding::Poisoned), _) => {}
                    (_, None) => {
                        acc.insert(key, FlatBinding::Poisoned);
                    }
                    (None, Some(module)) => {
                        let norm = NormName::intern(module.as_str());
                        acc.insert(key, FlatBinding::Module(module, norm));
                    }
                    (Some(FlatBinding::Module(_, prev_norm)), Some(module)) => {
                        if *prev_norm != NormName::intern(module.as_str()) {
                            acc.insert(key, FlatBinding::Poisoned);
                        }
                    }
                }
            }
            let map = acc
                .into_iter()
                .filter_map(|(k, b)| match b {
                    FlatBinding::Module(m, _) => Some((k, m)),
                    FlatBinding::Poisoned => None,
                })
                .collect();
            return Self {
                storage: BindingsStorage::Flat { base_scope, map },
                active_module_vars,
                assigned_module_var_exprs,
            };
        }

        let mut entries: FxHashMap<NormName, ScopedAssignMap> = FxHashMap::default();
        for (indexed, var, value, scope) in scan.assigns {
            let key = NormName::intern(var.as_str());
            if excluded.contains(&key) {
                continue;
            }
            let map = entries.entry(key).or_default();
            if indexed {
                insert_scoped_assign(map, scope, None);
                continue;
            }
            let Some((owner, target)) = common_module_call_owner_and_target(body, value) else {
                insert_scoped_assign(map, scope, None);
                continue;
            };
            let shadowed = owner_shadow_env(owner, &scope);
            let shadowed_slice = scope.env.intersect(shadowed);
            let unshadowed_slice = scope.env.without(shadowed);
            if !shadowed_slice.is_dead() {
                insert_scoped_assign(map, scope.with_env(shadowed_slice), None);
            }
            if !unshadowed_slice.is_dead() {
                insert_scoped_assign(map, scope.with_env(unshadowed_slice), Some(target));
            }
        }

        Self {
            storage: BindingsStorage::Scoped { base_scope, entries, expr_scopes: scan.expr_scopes },
            active_module_vars,
            assigned_module_var_exprs,
        }
    }

    /// Resolve `var_name` at receiver expression `expr`, returning the unambiguously bound
    /// common module in `expr`'s preprocessor scope, if any.
    pub(crate) fn resolve(&self, body: &Body, expr: ExprIdx, var_name: &Name) -> Option<&Name> {
        if body.is_await_expression(expr) {
            return None;
        }
        let key = NormName::intern(var_name.as_str());
        if self.active_module_vars.contains(&key) && !self.assigned_module_var_exprs.contains(&expr)
        {
            return None;
        }
        let use_scope = match &self.storage {
            BindingsStorage::Flat { base_scope, .. } => base_scope,
            BindingsStorage::Scoped { base_scope, expr_scopes, .. } => {
                expr_scopes.get(&expr).unwrap_or(base_scope)
            }
        };
        match &self.storage {
            BindingsStorage::Flat { map, .. } => map.get(&key),
            BindingsStorage::Scoped { entries, .. } => {
                let assigns = entries.get(&key)?;
                resolve_in_scope(assigns, use_scope)
            }
        }
    }
}

/// Per-body map `var(lowercased) → common-module name` for bindings guaranteed across the
/// whole detached body (assuming [`EnvScope::all`] because a detached [`Body`] does not
/// carry any enclosing module-level `#Если` directive).
///
/// Soundness is conservative — a variable binds to module `M` only when it unambiguously
/// holds that module across every modelled compilation environment:
/// - **every** `Stmt::Assign` to it resolves to the same `M` through an unshadowed library
///   owner, and the assignments together cover all modelled compilation environments; any
///   other assignment (including an indexed write, a shadowed owner, or a different module)
///   poisons it;
/// - it is **not a parameter** (a parameter carries an incoming value, so a use before the
///   reassignment, or on a branch where the reassignment did not run, would be wrong);
/// - it is **not a loop variable** (`Для`/`Для Каждого` rebind it to an element/counter
///   outside the `Stmt::Assign` channel).
pub fn common_module_var_bindings(body: &Body) -> FxHashMap<String, Name> {
    let empty_module_vars = FxHashMap::default();
    let bindings = CommonModuleBindings::build(body, EnvScope::all(), &empty_module_vars, false);
    match bindings.storage {
        BindingsStorage::Flat { map, .. } => {
            map.into_iter().map(|(k, m)| (k.as_str().to_string(), m)).collect()
        }
        BindingsStorage::Scoped { base_scope, entries, .. } => entries
            .into_iter()
            .filter_map(|(key, assigns)| {
                resolve_in_scope(&assigns, &base_scope)
                    .cloned()
                    .map(|m| (key.as_str().to_string(), m))
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(src: &str) -> Vec<(String, String)> {
        let parse = parser::parse(src);
        let module_bodies = crate::ModuleBodies::from_parse(&parse);
        let (_, lower_result) = module_bodies.iter_lower_results().next().expect("one method body");
        let mut v: Vec<(String, String)> = common_module_var_bindings(lower_result.body())
            .into_iter()
            .map(|(k, m)| (k, m.as_str().to_string()))
            .collect();
        v.sort();
        v
    }

    fn resolved_call_receivers(src: &str) -> Vec<(String, String)> {
        let parse = parser::parse(src);
        let module_bodies = crate::ModuleBodies::from_parse(&parse);
        let (key, lower_result) =
            module_bodies.iter_lower_results().next().expect("one method body");
        let body = lower_result.body();
        let resolved = CommonModuleBindings::for_body(
            body,
            module_bodies.method_env_scope(key),
            module_bodies.module_var_scopes(),
        );
        let mut out = Vec::new();
        for (_, expr) in body.exprs_iter() {
            if let Expr::Call { callee, .. } = expr {
                if let Expr::Field { base, field } = body.expr_idx(*callee) {
                    if let Expr::Path(name) = body.expr_idx(*base) {
                        if let Some(module) = resolved.resolve(body, *base, name) {
                            out.push((module.as_str().to_string(), field.as_str().to_string()));
                        }
                    }
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn binds_single_assignment() {
        let v = bindings(
            "Процедура Тест()\n    М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n    М.Метод();\nКонецПроцедуры",
        );
        assert_eq!(v, vec![("м".to_string(), "Утилиты".to_string())]);
    }

    #[test]
    fn client_accessor_also_binds() {
        let v = bindings(
            "Процедура Тест()\n    М = ОбщегоНазначенияКлиент.ОбщийМодуль(\"УтилитыКлиент\");\nКонецПроцедуры",
        );
        assert_eq!(v, vec![("м".to_string(), "УтилитыКлиент".to_string())]);
    }

    #[test]
    fn english_accessors_also_bind() {
        for (owner, module) in [
            ("Common", "Utilities"),
            ("CommonClient", "UtilitiesClient"),
            ("CommonUse", "Utilities"),
            ("CommonUseClient", "UtilitiesClient"),
        ] {
            let v = bindings(&format!(
                "Procedure Test()\n    M = {owner}.CommonModule(\"{module}\");\n    M.Method();\nEndProcedure",
            ));
            assert_eq!(v, vec![("m".to_string(), module.to_string())], "{owner}");
        }
    }

    #[test]
    fn accessor_names_do_not_cross_language_families() {
        for src in [
            "Procedure Test()\n    M = ОбщегоНазначения.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
            "Procedure Test()\n    M = Common.ОбщийМодуль(\"Utilities\");\n    M.Method();\nEndProcedure",
        ] {
            let v = bindings(src);
            assert!(
                v.is_empty(),
                "a method from the other language family must not bind, got {v:?}"
            );
        }
    }

    #[test]
    fn local_named_like_a_library_module_is_not_an_owner() {
        for src in [
            "Procedure Test()\n    Common = New Structure;\n    M = Common.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
            "Procedure Test()\n    Common[0] = 1;\n    M = Common.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
            "Procedure Test(Common)\n    M = Common.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
        ] {
            let v = bindings(src);
            assert!(v.is_empty(), "a shadowed owner must not bind, got {v:?} for:\n{src}");
        }
    }

    #[test]
    fn conditional_only_binding_is_not_exposed_as_whole_body_binding() {
        let v = bindings(
            "Procedure Run()\n\
             #If Server Then\n\
                 Files = CommonUse.CommonModule(\"Audit\");\n\
             #Else\n\
                 Files.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert!(v.is_empty(), "single-branch binding must not be treated as whole-body: {v:?}");
    }

    #[test]
    fn exhaustive_preproc_branches_binding_same_module_cover_whole_body() {
        let v = bindings(
            "Процедура Тест()\n\
             #Если Сервер Тогда\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"ПривилегМодуль\");\n\
             #Иначе\n\
                 М = ОбщегоНазначенияКлиент.ОбщийМодуль(\"ПривилегМодуль\");\n\
             #КонецЕсли\n\
                 М.Метод();\n\
             КонецПроцедуры",
        );
        assert_eq!(v, vec![("м".to_string(), "ПривилегМодуль".to_string())]);
    }

    #[test]
    fn shadow_in_overlapping_preproc_branch_blocks_binding_at_call_site() {
        // Positive control: without `#If Client` shadowing `Common`, the call site inside
        // `#If Server` resolves to `Utilities.Method`.
        let unshadowed = resolved_call_receivers(
            "Procedure Test()\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Utilities\");\n\
                 M.Method();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(unshadowed, vec![("Utilities".to_string(), "Method".to_string())]);

        // File-mode thick client compiles both `Server` and `Client` simultaneously, so
        // shadowing `Common` under `#If Client` blocks the call site under `#If Server`.
        let overlapped = resolved_call_receivers(
            "Procedure Test()\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Utilities\");\n\
                 M.Method();\n\
             #EndIf\n\
             #If Client Then\n\
                 Common = New Structure;\n\
             #EndIf\n\
             EndProcedure",
        );
        assert!(
            overlapped.is_empty(),
            "overlapping Server/Client shadow must block call-site resolution, got {overlapped:?}"
        );

        // Disjoint `#If ThinClient` shadow does NOT block `#If Server`.
        let disjoint = resolved_call_receivers(
            "Procedure Test()\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Utilities\");\n\
                 M.Method();\n\
             #EndIf\n\
             #If ThinClient Then\n\
                 Common = New Structure;\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(disjoint, vec![("Utilities".to_string(), "Method".to_string())]);

        // Nested unknown directive under `#If ThinClient` still cannot reach `#If Server`.
        let nested_unknown = resolved_call_receivers(
            "Procedure Run()\n\
             #If ThinClient Then\n\
             #If Windows Then\n\
                 Common = Warehouse;\n\
             #EndIf\n\
             #EndIf\n\
                 M = Common.CommonModule(\"Audit\");\n\
             #If Server Then\n\
                 M.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(nested_unknown, vec![("Audit".to_string(), "Save".to_string())]);
    }

    #[test]
    fn multi_arg_call_is_not_an_accessor() {
        for src in [
            "Procedure Test()\n    M = Common.CommonModule(\"Audit\", New Array);\n    M.Clear();\nEndProcedure",
            "Procedure Test()\n    M = Common.CommonModule(\"Audit\", );\n    M.Clear();\nEndProcedure",
        ] {
            let v = bindings(src);
            assert!(v.is_empty(), "multi-argument call must not bind, got {v:?}");
        }
    }

    #[test]
    fn torn_preprocessor_argument_is_not_bound() {
        let v = bindings(
            "Procedure Run()\n\
                 M = Common.CommonModule(\n\
             #If Server Then\n\
                     \"Audit\"\n\
             #Else\n\
                     \"ClientAudit\"\n\
             #EndIf\n\
                 );\n\
                 M.Save();\n\
             EndProcedure",
        );
        assert!(v.is_empty(), "torn preprocessor call must not bind to one branch: {v:?}");
    }

    #[test]
    fn same_function_name_in_another_module_is_not_an_accessor() {
        let v = bindings(
            "Procedure Test()\n    M = Warehouse.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
        );
        assert!(v.is_empty(), "only the library modules declare the accessor, got {v:?}");
    }

    #[test]
    fn reassignment_to_non_module_poisons() {
        let v = bindings(
            "Процедура Тест()\n    М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n    М = 1;\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "reassignment to a non-module must drop the binding, got {v:?}");
    }

    #[test]
    fn conflicting_modules_poison() {
        let v = bindings(
            "Процедура Тест()\n    М = ОбщегоНазначения.ОбщийМодуль(\"А\");\n    М = ОбщегоНазначения.ОбщийМодуль(\"Б\");\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "two different modules must drop the binding, got {v:?}");
    }

    #[test]
    fn parameter_receiver_is_not_bound() {
        // A parameter carries an incoming value; a use before the reassignment (or on a
        // branch where it did not run) would be misresolved, so parameters never bind.
        let v = bindings(
            "Процедура Тест(М)\n    М.СтарыйМетод();\n    М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "a parameter must never bind to a module, got {v:?}");
    }

    #[test]
    fn conditionally_assigned_parameter_is_not_bound() {
        let v = bindings(
            "Процедура Тест(М, Условие)\n    Если Условие Тогда\n        М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n    КонецЕсли;\n    М.Метод();\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "a conditionally-assigned parameter must not bind, got {v:?}");
    }

    #[test]
    fn loop_variable_is_not_bound() {
        let v = bindings(
            "Процедура Тест(Коллекция)\n    М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n    Для Каждого М Из Коллекция Цикл\n        М.Метод();\n    КонецЦикла;\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "a loop variable must not bind to a module, got {v:?}");
    }

    #[test]
    fn dotted_manager_form_is_ignored() {
        let v = bindings(
            "Процедура Тест()\n    М = ОбщегоНазначения.ОбщийМодуль(\"Справочники.Контрагенты\");\nКонецПроцедуры",
        );
        assert!(v.is_empty(), "dotted manager form must not bind, got {v:?}");
    }

    #[test]
    fn awaited_accessor_call_is_not_bound() {
        let v = bindings(
            "Async Procedure Test()\n    M = Await Common.CommonModule(\"Audit\");\n    M.Save();\nEndProcedure",
        );
        assert!(v.is_empty(), "awaited accessor call must not bind, got {v:?}");
    }

    #[test]
    fn unmodelled_shadow_lookup_preserves_branch_isolation() {
        // Sibling arms of the same unmodelled `#If` do not shadow each other.
        let sibling = resolved_call_receivers(
            "Procedure Run()\n\
             #If Windows Then\n\
                 Common = Warehouse;\n\
             #Else\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 M.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(sibling, vec![("Audit".to_string(), "Save".to_string())]);

        // An unrelated `#If Windows` block DOES shadow inside `#Else` of another `#If Windows`.
        let unrelated = resolved_call_receivers(
            "Procedure Run()\n\
             #If Windows Then\n\
                 Common = Warehouse;\n\
             #EndIf\n\
             #If Windows Then\n\
                 Common = Other;\n\
             #Else\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 M.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert!(
            unrelated.is_empty(),
            "shadow from separate #If block must block, got {unrelated:?}"
        );

        // Many independent unmodelled directives + many accessor calls stay fast and blocked.
        let many = format!(
            "Procedure Run()\n{}{}EndProcedure",
            "#If Windows Then\nCommon = Warehouse;\n#EndIf\n".repeat(1000),
            "M = Common.CommonModule(\"Audit\");\n".repeat(1000),
        );
        assert!(bindings(&many).is_empty());

        // Depth-2 sibling isolation under a shared outer unmodelled `#If`.
        let nested_sibling = resolved_call_receivers(
            "Procedure Run()\n\
             #If Windows Or Linux Then\n\
             #If Windows Then\n\
                 Common = Warehouse;\n\
             #Else\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 M.Save();\n\
             #EndIf\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(nested_sibling, vec![("Audit".to_string(), "Save".to_string())]);

        // Many independent inner unmodelled directives under a shared outer unmodelled `#If`
        // stay linear (O(depth) per lookup).
        let nested_many = format!(
            "Procedure Run()\n#If Windows Or Linux Then\n{}#EndIf\nEndProcedure",
            "#If Windows Then\nCommon = Warehouse;\n#Else\nM = Common.CommonModule(\"Audit\");\n#EndIf\n"
                .repeat(1000),
        );
        assert!(bindings(&nested_many).is_empty());
    }

    #[test]
    fn short_circuit_and_invalidates_following_statement_after_call() {
        let resolved = resolved_call_receivers(
            "Var M;\n\
             Procedure Run(Flag)\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 X = Flag And M.Read();\n\
                 M.Save();\n\
             EndProcedure",
        );
        assert_eq!(resolved, vec![("Audit".to_string(), "Read".to_string())]);
    }
}
