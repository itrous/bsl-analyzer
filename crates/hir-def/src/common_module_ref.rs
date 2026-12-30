//! Syntactic resolution of `Переменная = ОбщегоНазначения[Клиент].ОбщийМодуль("Имя")`
//! and of its English spellings, `Variable = Common[Use][Client].CommonModule("Name")`.
//!
//! The call graph (`call_graph`) and type inference (`hir-ty`) both need to attribute
//! `Переменная.Метод(...)` to the common module the variable was bound to. That binding
//! is decidable purely syntactically (a string literal plus the assignment target), with
//! no type information, so it lives here once and is consumed by both — avoiding the
//! parallel resolvers that drift apart.

use bsl_platform::security::{registry as security_registry, Category as SecurityCategory};
use cfg_types::{ExprId, IdConversion};
use intern::NormName;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use crate::{
    body::Body,
    execution_env::{EnvFlags, MOBILE_ALL, MOBILE_RUNTIMES},
    hir::{Expr, ExprIdx, Literal, Stmt, StmtIdx},
    name::Name,
    preproc_condition::{PreprocCondition, PreprocSymbol},
};

mod held_value;

use held_value::{HeldValue, VarEnvBinding};

const ALL_ENV_FLAGS: [EnvFlags; 7] = [
    EnvFlags::THIN_CLIENT,
    EnvFlags::WEB_CLIENT,
    EnvFlags::THICK_CLIENT_MANAGED,
    EnvFlags::THICK_CLIENT_ORDINARY,
    EnvFlags::SERVER,
    EnvFlags::MOBILE_CLIENT,
    EnvFlags::EXTERNAL_CONNECTION,
];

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
pub struct EnvScope {
    pub(crate) server_true: EnvFlags,
    pub(crate) server_false: EnvFlags,
    pub(crate) mobile: u8,
}

impl EnvScope {
    pub(crate) fn from_mode_envs(modes: crate::execution_env::ModeEnvs) -> Self {
        Self {
            server_true: modes.possible[1],
            server_false: modes.possible[0],
            mobile: modes.possible_mobile,
        }
    }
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

    fn single_bits(self) -> impl Iterator<Item = EnvScope> {
        let st = ALL_ENV_FLAGS
            .into_iter()
            .filter(move |&f| self.server_true.intersects(f))
            .map(|f| EnvScope { server_true: f, server_false: EnvFlags::EMPTY, mobile: 0 });
        let sf = ALL_ENV_FLAGS
            .into_iter()
            .filter(move |&f| self.server_false.intersects(f))
            .map(|f| EnvScope { server_true: EnvFlags::EMPTY, server_false: f, mobile: 0 });
        let mob = MOBILE_RUNTIMES
            .into_iter()
            .filter(move |&(bit, _)| (self.mobile & bit) != 0)
            .map(|(bit, _)| EnvScope {
                server_true: EnvFlags::EMPTY,
                server_false: EnvFlags::EMPTY,
                mobile: bit,
            });
        st.chain(sf).chain(mob)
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
    let (_, _, target) = common_module_call_owner_and_target(body, value)?;
    Some(target)
}

pub(crate) fn common_module_call_owner_and_target(
    body: &Body,
    value: ExprIdx,
) -> Option<(ExprId, &Name, Name)> {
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
    let owner_expr = ExprId::from_idx(*base);
    if body.is_torn_expression(owner_expr) || body.is_await_expression(*base) {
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
    Some((owner_expr, base_name, Name::new(name_lit)))
}

/// Whether `value` is the plain literal `Неопределено` / `Undefined`.
fn is_undefined_literal(body: &Body, value: ExprIdx) -> bool {
    matches!(body.expr_idx(value), Expr::Literal(Literal::Undefined))
        && !body.is_await_expression(value)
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

#[derive(Default)]
struct BodyScan<'a> {
    has_preproc: bool,
    local_shadows: FxHashMap<NormName, LocalShadowSet>,
    loop_vars: FxHashSet<NormName>,
    candidates: FxHashSet<NormName>,
    assigns: Vec<(bool, &'a Name, ExprIdx, PreprocScope)>,
    /// Scope of every statement; `None` when the caller does not ask for them.
    stmt_scopes: Option<FxHashMap<StmtIdx, PreprocScope>>,
}

fn scan_stmts<'a>(
    body: &'a Body,
    stmts: &[StmtIdx],
    scope: &PreprocScope,
    scan: &mut BodyScan<'a>,
) {
    for &stmt_idx in stmts {
        if let Some(stmt_scopes) = &mut scan.stmt_scopes {
            stmt_scopes.insert(stmt_idx, scope.clone());
        }
        match body.stmt_idx(stmt_idx) {
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let key = NormName::intern(body.binding_idx(binding).name.as_str());
                    scan.local_shadows.entry(key).or_default().insert(scope.clone());
                }
            }
            Stmt::Assign { target, value } => {
                if let Some((indexed, name)) = assignment_target_base(body, *target) {
                    let key = NormName::intern(name.as_str());
                    scan.local_shadows.entry(key).or_default().insert(scope.clone());
                    if !indexed && common_module_call_owner_and_target(body, *value).is_some() {
                        scan.candidates.insert(key);
                    }
                    scan.assigns.push((indexed, name, *value, scope.clone()));
                }
            }
            Stmt::If(if_stmt) => {
                scan_stmts(body, &if_stmt.then_branch, scope, scan);
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    scan_stmts(body, branch, scope, scan);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    scan_stmts(body, branch, scope, scan);
                }
            }
            Stmt::PreprocIf(preproc) => {
                scan.has_preproc = true;
                let mut rem = scope.env;
                let then_modelled = is_scope_modelled(&preproc.condition);
                let mut all_prior_modelled = then_modelled;

                let then_env = rem.take_branch(&preproc.condition);
                let then_scope = scope.with_branch(stmt_idx, 0, then_env, then_modelled);
                scan_stmts(body, &preproc.then_branch, &then_scope, scan);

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
                    scan_stmts(body, branch, &elsif_scope, scan);
                }

                if let Some(branch) = &preproc.else_branch {
                    let else_idx = preproc.elsif_branches.len() + 1;
                    let else_scope = scope.with_branch(stmt_idx, else_idx, rem, all_prior_modelled);
                    scan_stmts(body, branch, &else_scope, scan);
                }
            }
            Stmt::While { body: loop_body, .. } => {
                scan_stmts(body, loop_body, scope, scan);
            }
            Stmt::For { var, body: loop_body, .. } | Stmt::ForEach { var, body: loop_body, .. } => {
                let key = NormName::intern(body.binding_idx(*var).name.as_str());
                scan.loop_vars.insert(key);
                scan.local_shadows.entry(key).or_default().insert(scope.clone());
                scan_stmts(body, loop_body, scope, scan);
            }
            Stmt::Try { body: try_body, except } => {
                scan_stmts(body, try_body, scope, scan);
                scan_stmts(body, except, scope, scan);
            }
            Stmt::Expr(_)
            | Stmt::Execute { .. }
            | Stmt::Return { .. }
            | Stmt::Raise { .. }
            | Stmt::AddHandler { .. }
            | Stmt::RemoveHandler { .. }
            | Stmt::Break
            | Stmt::Continue
            | Stmt::Goto(_)
            | Stmt::Label(_) => {}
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

fn is_eval_call(body: &Body, callee: ExprIdx) -> bool {
    matches!(
        body.expr_idx(callee),
        Expr::Path(name)
            if security_registry()
                .lookup_global(name.as_str())
                .is_some_and(|e| matches!(e.category, SecurityCategory::ExecuteExternalCode))
    )
}

#[derive(Clone, Default)]
struct FlowState {
    vars: FxHashMap<NormName, VarEnvBinding>,
}

impl FlowState {
    fn set_var(&mut self, var: NormName, env: EnvScope, module: Name) {
        if env.is_dead() {
            return;
        }
        self.vars.entry(var).or_default().set(env, module);
    }

    fn set_undefined(&mut self, var: NormName, env: EnvScope) {
        if env.is_dead() {
            return;
        }
        self.vars.entry(var).or_default().set_undefined(env);
    }

    fn kill_var(&mut self, var: NormName, env: EnvScope) {
        if env.is_dead() {
            return;
        }
        if let Some(binding) = self.vars.get_mut(&var) {
            binding.kill(env);
            if binding.is_empty() {
                self.vars.remove(&var);
            }
        }
    }

    fn kill_module_vars(
        &mut self,
        env: EnvScope,
        module_var_scopes: &FxHashMap<NormName, EnvScope>,
    ) {
        if env.is_dead() || module_var_scopes.is_empty() || self.vars.is_empty() {
            return;
        }
        self.vars.retain(|var, binding| {
            if let Some(&var_env) = module_var_scopes.get(var) {
                let overlap = env.intersect(var_env);
                if !overlap.is_dead() {
                    binding.kill(overlap);
                }
            }
            !binding.is_empty()
        });
    }

    fn kill_all(&mut self, env: EnvScope) {
        if env.is_dead() || self.vars.is_empty() {
            return;
        }
        self.vars.retain(|_, binding| {
            binding.kill(env);
            !binding.is_empty()
        });
    }

    fn narrow(&mut self, env: EnvScope) {
        if env.is_dead() {
            self.vars.clear();
            return;
        }
        self.vars.retain(|_, binding| {
            binding.narrow(env);
            !binding.is_empty()
        });
    }

    fn resolve(&self, var: NormName, use_env: EnvScope) -> Option<&Name> {
        self.vars.get(&var)?.resolve(use_env)
    }
}

/// Merge non-terminated branch states for `If`, `PreprocIf`, `Try`, or `Ternary`.
///
/// For any environment bit `b`, variable `V` holds module `M` after the join iff at least
/// one branch covering `b` binds `V` to `M` and every other one binds it to `M` or to
/// `Неопределено`; `V` holds `Неопределено` iff it does in all of them. Either way `V` is
/// present in every covering branch, so any of them can seed the candidates. Iterating over
/// the bounded 17 bits of [`EnvScope`] and seeding each bit from the smallest covering
/// branch guarantees O(B + Σ|state_i|) worst-case work across arbitrary branch shapes.
fn merge_branches(branches: &[(EnvScope, FlowState)]) -> FlowState {
    if branches.is_empty() {
        return FlowState::default();
    }
    if branches.len() == 1 {
        let (env, state) = &branches[0];
        let mut out = state.clone();
        out.narrow(*env);
        return out;
    }

    let all_env = branches.iter().fold(EnvScope::empty(), |acc, (env, _)| acc.union(*env));
    let mut merged = FlowState::default();
    for bit_env in all_env.single_bits() {
        let Some((min_idx, (_, min_state))) = branches
            .iter()
            .enumerate()
            .filter(|(_, (env, _))| env.may_overlap(bit_env))
            .min_by_key(|(_, (_, state))| state.vars.len())
        else {
            continue;
        };
        if min_state.vars.is_empty() {
            continue;
        }
        let mut agreed: Vec<(NormName, HeldValue<'_>)> = min_state
            .vars
            .iter()
            .filter_map(|(&var, binding)| binding.held_in(bit_env).map(|held| (var, held)))
            .collect();
        if agreed.is_empty() {
            continue;
        }
        for (idx, (env, state)) in branches.iter().enumerate() {
            if idx == min_idx || !env.may_overlap(bit_env) {
                continue;
            }
            agreed.retain_mut(|(var, held)| {
                let other = state.vars.get(var).and_then(|b| b.held_in(bit_env));
                match (*held, other) {
                    (_, None) => false,
                    (_, Some(HeldValue::Undefined)) => true,
                    (HeldValue::Undefined, Some(module)) => {
                        *held = module;
                        true
                    }
                    (HeldValue::Module(key, _), Some(HeldValue::Module(other_key, _))) => {
                        key == other_key
                    }
                }
            });
            if agreed.is_empty() {
                break;
            }
        }
        for (var, held) in agreed {
            match held {
                HeldValue::Undefined => merged.set_undefined(var, bit_env),
                HeldValue::Module(_, name) => merged.set_var(var, bit_env, name.clone()),
            }
        }
    }
    merged
}

#[derive(Clone, Default)]
struct StmtEffects {
    kills_all: EnvScope,
    kills_module_vars: EnvScope,
    killed_vars: FxHashMap<NormName, EnvScope>,
}

impl StmtEffects {
    fn kill_var(&mut self, var: NormName, env: EnvScope) {
        if env.is_dead() {
            return;
        }
        let entry = self.killed_vars.entry(var).or_default();
        *entry = entry.union(env);
    }

    fn merge_from(&mut self, other: &StmtEffects) {
        self.kills_all = self.kills_all.union(other.kills_all);
        self.kills_module_vars = self.kills_module_vars.union(other.kills_module_vars);
        for (&var, &env) in &other.killed_vars {
            self.kill_var(var, env);
        }
    }

    fn apply(
        &self,
        state: &mut FlowState,
        active_env: EnvScope,
        module_var_scopes: &FxHashMap<NormName, EnvScope>,
    ) {
        state.kill_all(self.kills_all.intersect(active_env));
        state.kill_module_vars(self.kills_module_vars.intersect(active_env), module_var_scopes);
        for (&var, &env) in &self.killed_vars {
            state.kill_var(var, env.intersect(active_env));
        }
    }
}

/// Environments where a parameter, a module-level `Перем` or a local binding that can
/// compile together with `scope` takes over the global `name`.
fn name_shadow_env(
    name: &Name,
    scope: &PreprocScope,
    param_shadows: &FxHashSet<NormName>,
    module_var_scopes: &FxHashMap<NormName, EnvScope>,
    local_shadows: &FxHashMap<NormName, LocalShadowSet>,
) -> EnvScope {
    let key = NormName::intern(name.as_str());
    if param_shadows.contains(&key) {
        return scope.env;
    }
    let mut shadowed = EnvScope::empty();
    if let Some(&var_env) = module_var_scopes.get(&key) {
        if var_env.may_overlap(scope.env) {
            shadowed = shadowed.union(var_env);
        }
    }
    if let Some(local_set) = local_shadows.get(&key) {
        shadowed = shadowed.union(local_set.shadowed_env_at(scope));
    }
    shadowed
}

pub(crate) fn dead_stmts(body: &Body, method_env: EnvScope) -> FxHashSet<StmtIdx> {
    let base_scope = PreprocScope::from_env(method_env);
    let mut scan = BodyScan { stmt_scopes: Some(FxHashMap::default()), ..BodyScan::default() };
    scan_stmts(body, body.body_stmts_typed(), &base_scope, &mut scan);
    scan.stmt_scopes
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(stmt, scope)| scope.env.is_dead().then_some(stmt))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GlobalReadState {
    LiveUnshadowed,
    LiveShadowed,
    Dead,
}

/// Classify each global `name` read in `reads` as live-unshadowed, live-shadowed, or dead
/// (`scope.env.is_dead()`).
pub(crate) fn classify_global_reads<'a>(
    body: &Body,
    method_env: EnvScope,
    module_var_scopes: &FxHashMap<NormName, EnvScope>,
    reads: impl Iterator<Item = (ExprId, &'a Name)>,
) -> FxHashMap<ExprId, GlobalReadState> {
    let base_scope = PreprocScope::from_env(method_env);
    let mut scan = BodyScan { stmt_scopes: Some(FxHashMap::default()), ..BodyScan::default() };
    scan_stmts(body, body.body_stmts_typed(), &base_scope, &mut scan);
    let BodyScan { local_shadows, stmt_scopes, .. } = scan;
    let stmt_scopes = stmt_scopes.unwrap_or_default();
    let param_shadows: FxHashSet<NormName> =
        body.params().map(|param| NormName::intern(body.binding(param).name.as_str())).collect();
    let enclosing_stmts = body.build_enclosing_stmt_index();

    reads
        .map(|(expr, name)| {
            let scope = enclosing_stmts[expr.into_raw().into_u32() as usize]
                .and_then(|stmt| stmt_scopes.get::<StmtIdx>(&stmt.to_idx()))
                .unwrap_or(&base_scope);
            let state = if scope.env.is_dead() {
                GlobalReadState::Dead
            } else if name_shadow_env(
                name,
                scope,
                &param_shadows,
                module_var_scopes,
                &local_shadows,
            )
            .intersect(scope.env)
            .is_dead()
            {
                GlobalReadState::LiveUnshadowed
            } else {
                GlobalReadState::LiveShadowed
            };
            (expr, state)
        })
        .collect()
}

struct FlowContext<'a> {
    body: &'a Body,
    module_var_scopes: &'a FxHashMap<NormName, EnvScope>,
    local_shadows: &'a FxHashMap<NormName, LocalShadowSet>,
    param_shadows: &'a FxHashSet<NormName>,
    by_ref_params: &'a FxHashSet<NormName>,
    candidates: &'a FxHashSet<NormName>,
    effects_cache: FxHashMap<StmtIdx, StmtEffects>,
    resolved_exprs: FxHashMap<ExprIdx, Name>,
}

impl<'a> FlowContext<'a> {
    fn owner_shadow_env(&self, owner: &Name, scope: &PreprocScope) -> EnvScope {
        name_shadow_env(
            owner,
            scope,
            self.param_shadows,
            self.module_var_scopes,
            self.local_shadows,
        )
    }

    fn collect_expr_effects(&self, expr_idx: ExprIdx, env: EnvScope, effects: &mut StmtEffects) {
        if self.body.is_torn_expression(ExprId::from_idx(expr_idx)) {
            effects.kills_all = effects.kills_all.union(env);
            return;
        }
        if self.body.is_await_expression(expr_idx) {
            effects.kills_module_vars = effects.kills_module_vars.union(env);
        }
        match self.body.expr_idx(expr_idx) {
            Expr::Call { callee, args } => {
                if is_eval_call(self.body, *callee) {
                    effects.kills_all = effects.kills_all.union(env);
                }
                self.collect_expr_effects(*callee, env, effects);
                for &arg in args.iter() {
                    if let Expr::Path(name) = self.body.expr_idx(arg) {
                        let key = NormName::intern(name.as_str());
                        if self.candidates.contains(&key) {
                            effects.kill_var(key, env);
                        }
                    }
                    self.collect_expr_effects(arg, env, effects);
                }
                effects.kills_module_vars = effects.kills_module_vars.union(env);
            }
            Expr::MethodCall { receiver, args, .. } => {
                self.collect_expr_effects(*receiver, env, effects);
                for &arg in args.iter() {
                    if let Expr::Path(name) = self.body.expr_idx(arg) {
                        let key = NormName::intern(name.as_str());
                        if self.candidates.contains(&key) {
                            effects.kill_var(key, env);
                        }
                    }
                    self.collect_expr_effects(arg, env, effects);
                }
                effects.kills_module_vars = effects.kills_module_vars.union(env);
            }
            Expr::New { args, .. } => {
                for &arg in args.iter() {
                    self.collect_expr_effects(arg, env, effects);
                }
                effects.kills_module_vars = effects.kills_module_vars.union(env);
            }
            Expr::Await { expr } => {
                self.collect_expr_effects(*expr, env, effects);
                effects.kills_module_vars = effects.kills_module_vars.union(env);
            }
            _ => {
                crate::body::events::for_each_expr_child(self.body, expr_idx, &mut |child| {
                    self.collect_expr_effects(child, env, effects);
                });
            }
        }
    }

    fn compound_effects(
        &mut self,
        stmt_idx: StmtIdx,
        stmts: &[StmtIdx],
        env: EnvScope,
    ) -> StmtEffects {
        if let Some(cached) = self.effects_cache.get(&stmt_idx) {
            return cached.clone();
        }
        let mut effects = StmtEffects::default();
        self.collect_stmts_effects(stmts, env, &mut effects);
        self.effects_cache.insert(stmt_idx, effects.clone());
        effects
    }

    fn collect_stmts_effects(
        &mut self,
        stmts: &[StmtIdx],
        env: EnvScope,
        effects: &mut StmtEffects,
    ) {
        if env.is_dead() {
            return;
        }
        for &stmt_idx in stmts {
            match self.body.stmt_idx(stmt_idx) {
                Stmt::Assign { target, value } => {
                    self.collect_expr_effects(*target, env, effects);
                    self.collect_expr_effects(*value, env, effects);
                    if self.body.is_torn_expression(ExprId::from_idx(*target))
                        || self.body.is_torn_expression(ExprId::from_idx(*value))
                    {
                        effects.kills_all = effects.kills_all.union(env);
                        continue;
                    }
                    match self.body.expr_idx(*target) {
                        Expr::Path(name) => {
                            let key = NormName::intern(name.as_str());
                            if self.by_ref_params.contains(&key) {
                                effects.kills_module_vars = effects.kills_module_vars.union(env);
                            }
                            // `Неопределено` cannot contradict the module held on entry.
                            if self.candidates.contains(&key)
                                && !is_undefined_literal(self.body, *value)
                            {
                                effects.kill_var(key, env);
                            }
                        }
                        _ => {
                            if let Some((_, base_name)) = assignment_target_base(self.body, *target)
                            {
                                let key = NormName::intern(base_name.as_str());
                                if self.candidates.contains(&key) {
                                    effects.kill_var(key, env);
                                }
                            }
                            effects.kills_module_vars = effects.kills_module_vars.union(env);
                        }
                    }
                }
                Stmt::Expr(expr) => {
                    self.collect_expr_effects(*expr, env, effects);
                }
                Stmt::If(if_stmt) => {
                    self.collect_expr_effects(if_stmt.condition, env, effects);
                    self.collect_stmts_effects(&if_stmt.then_branch, env, effects);
                    for (cond, branch) in if_stmt.elsif_branches.iter() {
                        self.collect_expr_effects(*cond, env, effects);
                        self.collect_stmts_effects(branch, env, effects);
                    }
                    if let Some(branch) = &if_stmt.else_branch {
                        self.collect_stmts_effects(branch, env, effects);
                    }
                }
                Stmt::PreprocIf(preproc) => {
                    let mut rem = env;
                    let then_env = rem.take_branch(&preproc.condition);
                    self.collect_stmts_effects(&preproc.then_branch, then_env, effects);
                    for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                        let elsif_env = match preproc.elsif_conditions.get(idx) {
                            Some(cond) => rem.take_branch(cond),
                            None => rem,
                        };
                        self.collect_stmts_effects(branch, elsif_env, effects);
                    }
                    if let Some(branch) = &preproc.else_branch {
                        self.collect_stmts_effects(branch, rem, effects);
                    }
                }
                Stmt::While { condition, body: loop_body } => {
                    self.collect_expr_effects(*condition, env, effects);
                    let sub = self.compound_effects(stmt_idx, loop_body, env);
                    effects.merge_from(&sub);
                }
                Stmt::For { var, from, to, body: loop_body } => {
                    self.collect_expr_effects(*from, env, effects);
                    self.collect_expr_effects(*to, env, effects);
                    let key = NormName::intern(self.body.binding_idx(*var).name.as_str());
                    if self.by_ref_params.contains(&key) {
                        effects.kills_module_vars = effects.kills_module_vars.union(env);
                    }
                    if self.candidates.contains(&key) {
                        effects.kill_var(key, env);
                    }
                    let sub = self.compound_effects(stmt_idx, loop_body, env);
                    effects.merge_from(&sub);
                }
                Stmt::ForEach { var, collection, body: loop_body } => {
                    self.collect_expr_effects(*collection, env, effects);
                    let key = NormName::intern(self.body.binding_idx(*var).name.as_str());
                    if self.by_ref_params.contains(&key) {
                        effects.kills_module_vars = effects.kills_module_vars.union(env);
                    }
                    if self.candidates.contains(&key) {
                        effects.kill_var(key, env);
                    }
                    let sub = self.compound_effects(stmt_idx, loop_body, env);
                    effects.merge_from(&sub);
                }
                Stmt::Try { body: try_body, except } => {
                    let sub = self.compound_effects(stmt_idx, try_body, env);
                    effects.merge_from(&sub);
                    self.collect_stmts_effects(except, env, effects);
                }
                Stmt::Return { value } => {
                    if let Some(expr) = value {
                        self.collect_expr_effects(*expr, env, effects);
                    }
                }
                Stmt::Raise { value } => {
                    if let Some(expr) = value {
                        self.collect_expr_effects(*expr, env, effects);
                    }
                    if self.body.has_omitted_raise_args(stmt_idx) {
                        // `lower_raise_stmt` keeps only the first argument of multi-arg
                        // `Raise(...)`; omitted arguments may mutate module or by-ref locals.
                        effects.kills_all = effects.kills_all.union(env);
                    }
                }
                Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                    self.collect_expr_effects(*event, env, effects);
                    self.collect_expr_effects(*handler, env, effects);
                    effects.kills_module_vars = effects.kills_module_vars.union(env);
                }
                Stmt::Execute { .. } | Stmt::Goto(_) | Stmt::Label(_) => {
                    effects.kills_all = effects.kills_all.union(env);
                }
                Stmt::VarDecl { .. } | Stmt::Break | Stmt::Continue => {}
            }
        }
    }

    fn walk_expr(&mut self, expr_idx: ExprIdx, live_env: EnvScope, state: &mut FlowState) {
        if live_env.is_dead() {
            return;
        }
        if self.body.is_torn_expression(ExprId::from_idx(expr_idx)) {
            // Discarded `#Если` branch of a torn expression may contain calls or writes.
            state.kill_all(live_env);
            return;
        }
        match self.body.expr_idx(expr_idx) {
            Expr::Call { callee, args } => {
                // 1C evaluates the receiver before arguments.
                if !self.body.is_await_expression(*callee) {
                    if let Expr::Field { base, .. } = self.body.expr_idx(*callee) {
                        if !self.body.is_await_expression(*base) {
                            if let Expr::Path(name) = self.body.expr_idx(*base) {
                                let key = NormName::intern(name.as_str());
                                if let Some(module) = state.resolve(key, live_env) {
                                    self.resolved_exprs.insert(*base, module.clone());
                                }
                            } else {
                                self.walk_expr(*base, live_env, state);
                            }
                        } else {
                            self.walk_expr(*base, live_env, state);
                        }
                    } else {
                        self.walk_expr(*callee, live_env, state);
                    }
                } else {
                    self.walk_expr(*callee, live_env, state);
                }
                for &arg in args.iter() {
                    self.walk_expr(arg, live_env, state);
                }
                if is_eval_call(self.body, *callee) {
                    // `Вычислить` / `Eval` runs in the caller's local scope and can pass any
                    // local variable by reference.
                    state.kill_all(live_env);
                } else {
                    // Any bare `Expr::Path` argument may be overwritten through a by-ref
                    // parameter, and the call itself may mutate module-level `Перем`s.
                    for &arg in args.iter() {
                        if let Expr::Path(name) = self.body.expr_idx(arg) {
                            state.kill_var(NormName::intern(name.as_str()), live_env);
                        }
                    }
                    state.kill_module_vars(live_env, self.module_var_scopes);
                }
            }
            Expr::MethodCall { receiver, args, .. } => {
                self.walk_expr(*receiver, live_env, state);
                for &arg in args.iter() {
                    self.walk_expr(arg, live_env, state);
                }
                for &arg in args.iter() {
                    if let Expr::Path(name) = self.body.expr_idx(arg) {
                        state.kill_var(NormName::intern(name.as_str()), live_env);
                    }
                }
                state.kill_module_vars(live_env, self.module_var_scopes);
            }
            Expr::New { args, .. } => {
                for &arg in args.iter() {
                    self.walk_expr(arg, live_env, state);
                }
                state.kill_module_vars(live_env, self.module_var_scopes);
            }
            Expr::Ternary { condition, then_expr, else_expr } => {
                self.walk_expr(*condition, live_env, state);
                let mut then_state = state.clone();
                self.walk_expr(*then_expr, live_env, &mut then_state);
                let mut else_state = state.clone();
                self.walk_expr(*else_expr, live_env, &mut else_state);
                *state = merge_branches(&[(live_env, then_state), (live_env, else_state)]);
            }
            Expr::Await { expr } => {
                self.walk_expr(*expr, live_env, state);
                state.kill_module_vars(live_env, self.module_var_scopes);
            }
            _ => {
                crate::body::events::for_each_expr_child(self.body, expr_idx, &mut |child| {
                    self.walk_expr(child, live_env, state);
                });
            }
        }
        if self.body.is_await_expression(expr_idx) {
            // `Await` suspends the async method; another method on the same module
            // instance may overwrite any module-level `Перем` before resumption.
            state.kill_module_vars(live_env, self.module_var_scopes);
        }
    }

    /// Forward-analyze `stmts` under compile-time `scope` and currently reachable `live_env`,
    /// returning the `EnvScope` that falls through past the end of `stmts`.
    fn analyze_stmts(
        &mut self,
        stmts: &[StmtIdx],
        scope: &PreprocScope,
        mut live_env: EnvScope,
        state: &mut FlowState,
    ) -> EnvScope {
        for &stmt_idx in stmts {
            match self.body.stmt_idx(stmt_idx) {
                Stmt::Assign { target, value } => {
                    if live_env.is_dead() {
                        continue;
                    }
                    // 1C evaluates the assignment target before the right-hand value.
                    self.walk_expr(*target, live_env, state);
                    self.walk_expr(*value, live_env, state);
                    if self.body.is_torn_expression(ExprId::from_idx(*target))
                        || self.body.is_torn_expression(ExprId::from_idx(*value))
                    {
                        state.kill_all(live_env);
                        continue;
                    }
                    match self.body.expr_idx(*target) {
                        Expr::Path(name) => {
                            let key = NormName::intern(name.as_str());
                            if self.by_ref_params.contains(&key) {
                                // A by-ref parameter can alias any module-level `Перем`.
                                state.kill_module_vars(live_env, self.module_var_scopes);
                            }
                            if self.param_shadows.contains(&key) {
                                continue;
                            }
                            if let Some((_, owner, target_module)) =
                                common_module_call_owner_and_target(self.body, *value)
                            {
                                let cur_scope = scope.with_env(live_env);
                                let shadowed = self.owner_shadow_env(owner, &cur_scope);
                                let shadowed_slice = live_env.intersect(shadowed);
                                let unshadowed_slice = live_env.without(shadowed);
                                state.kill_var(key, shadowed_slice);
                                state.set_var(key, unshadowed_slice, target_module);
                            } else if self.candidates.contains(&key)
                                && is_undefined_literal(self.body, *value)
                            {
                                state.set_undefined(key, live_env);
                            } else {
                                state.kill_var(key, live_env);
                            }
                        }
                        _ => {
                            if let Some((_, base_name)) = assignment_target_base(self.body, *target)
                            {
                                state.kill_var(NormName::intern(base_name.as_str()), live_env);
                            }
                            // A field/index write (`ThisObject.M = …`, `Alias.M = …`) can
                            // overwrite an exported module variable without naming it.
                            state.kill_module_vars(live_env, self.module_var_scopes);
                        }
                    }
                }
                Stmt::Expr(expr) => {
                    if !live_env.is_dead() {
                        self.walk_expr(*expr, live_env, state);
                    }
                }
                Stmt::If(if_stmt) => {
                    if !live_env.is_dead() {
                        self.walk_expr(if_stmt.condition, live_env, state);
                    }
                    let mut live_branches: Vec<(EnvScope, FlowState)> = Vec::new();
                    let mut then_state = state.clone();
                    let then_live =
                        self.analyze_stmts(&if_stmt.then_branch, scope, live_env, &mut then_state);
                    if !then_live.is_dead() {
                        live_branches.push((then_live, then_state));
                    }
                    for (cond, branch) in if_stmt.elsif_branches.iter() {
                        if !live_env.is_dead() {
                            self.walk_expr(*cond, live_env, state);
                        }
                        let mut br_state = state.clone();
                        let br_live = self.analyze_stmts(branch, scope, live_env, &mut br_state);
                        if !br_live.is_dead() {
                            live_branches.push((br_live, br_state));
                        }
                    }
                    if let Some(branch) = &if_stmt.else_branch {
                        let mut else_state = state.clone();
                        let else_live =
                            self.analyze_stmts(branch, scope, live_env, &mut else_state);
                        if !else_live.is_dead() {
                            live_branches.push((else_live, else_state));
                        }
                    } else if !live_env.is_dead() {
                        live_branches.push((live_env, state.clone()));
                    }
                    live_env = live_branches
                        .iter()
                        .fold(EnvScope::empty(), |acc, (env, _)| acc.union(*env));
                    *state = merge_branches(&live_branches);
                }
                Stmt::PreprocIf(preproc) => {
                    let mut rem = scope.env;
                    let then_modelled = is_scope_modelled(&preproc.condition);
                    let mut all_prior_modelled = then_modelled;
                    let mut live_branches: Vec<(EnvScope, FlowState)> = Vec::new();

                    let then_env = rem.take_branch(&preproc.condition);
                    if !then_env.is_dead() {
                        let then_scope = scope.with_branch(stmt_idx, 0, then_env, then_modelled);
                        let then_in_live = then_env.intersect(live_env);
                        let mut then_state = state.clone();
                        then_state.narrow(then_in_live);
                        let out_live = self.analyze_stmts(
                            &preproc.then_branch,
                            &then_scope,
                            then_in_live,
                            &mut then_state,
                        );
                        if !out_live.is_dead() {
                            live_branches.push((out_live, then_state));
                        }
                    }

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
                        if !elsif_env.is_dead() {
                            let elsif_scope =
                                scope.with_branch(stmt_idx, idx + 1, elsif_env, branch_modelled);
                            let elsif_in_live = elsif_env.intersect(live_env);
                            let mut br_state = state.clone();
                            br_state.narrow(elsif_in_live);
                            let out_live = self.analyze_stmts(
                                branch,
                                &elsif_scope,
                                elsif_in_live,
                                &mut br_state,
                            );
                            if !out_live.is_dead() {
                                live_branches.push((out_live, br_state));
                            }
                        }
                    }

                    if let Some(branch) = &preproc.else_branch {
                        if !rem.is_dead() {
                            let else_idx = preproc.elsif_branches.len() + 1;
                            let else_scope =
                                scope.with_branch(stmt_idx, else_idx, rem, all_prior_modelled);
                            let else_in_live = rem.intersect(live_env);
                            let mut else_state = state.clone();
                            else_state.narrow(else_in_live);
                            let out_live = self.analyze_stmts(
                                branch,
                                &else_scope,
                                else_in_live,
                                &mut else_state,
                            );
                            if !out_live.is_dead() {
                                live_branches.push((out_live, else_state));
                            }
                        }
                    } else {
                        let else_in_live = rem.intersect(live_env);
                        if !else_in_live.is_dead() {
                            let mut else_state = state.clone();
                            else_state.narrow(else_in_live);
                            live_branches.push((else_in_live, else_state));
                        }
                    }

                    live_env = live_branches
                        .iter()
                        .fold(EnvScope::empty(), |acc, (env, _)| acc.union(*env));
                    *state = merge_branches(&live_branches);
                }
                Stmt::Try { body: try_body, except } => {
                    let mut try_state = state.clone();
                    let try_live = self.analyze_stmts(try_body, scope, live_env, &mut try_state);

                    let mut except_state = state.clone();
                    let except_in_live = if !live_env.is_dead() {
                        let effects = self.compound_effects(stmt_idx, try_body, live_env);
                        effects.apply(&mut except_state, live_env, self.module_var_scopes);
                        live_env
                    } else if !try_live.is_dead() {
                        // A label inside `try_body` resurrected execution; an exception after
                        // that label can enter `except` with unknown state.
                        except_state.vars.clear();
                        try_live
                    } else {
                        EnvScope::empty()
                    };
                    let except_live =
                        self.analyze_stmts(except, scope, except_in_live, &mut except_state);

                    let mut live_branches = Vec::new();
                    if !try_live.is_dead() {
                        live_branches.push((try_live, try_state));
                    }
                    if !except_live.is_dead() {
                        live_branches.push((except_live, except_state));
                    }
                    live_env = live_branches
                        .iter()
                        .fold(EnvScope::empty(), |acc, (env, _)| acc.union(*env));
                    *state = merge_branches(&live_branches);
                }
                Stmt::While { condition, body: loop_body } => {
                    if !live_env.is_dead() {
                        let mut cond_effects = StmtEffects::default();
                        self.collect_expr_effects(*condition, live_env, &mut cond_effects);
                        cond_effects.apply(state, live_env, self.module_var_scopes);
                        let body_effects = self.compound_effects(stmt_idx, loop_body, live_env);
                        body_effects.apply(state, live_env, self.module_var_scopes);
                        self.walk_expr(*condition, live_env, state);
                        let mut body_state = state.clone();
                        self.analyze_stmts(loop_body, scope, live_env, &mut body_state);
                    } else {
                        let mut body_state = FlowState::default();
                        let body_live = self.analyze_stmts(
                            loop_body,
                            scope,
                            EnvScope::empty(),
                            &mut body_state,
                        );
                        if !body_live.is_dead() {
                            live_env = body_live;
                            state.vars.clear();
                        }
                    }
                }
                Stmt::For { var, from, to, body: loop_body } => {
                    if !live_env.is_dead() {
                        self.walk_expr(*from, live_env, state);
                        self.walk_expr(*to, live_env, state);
                        let var_key = NormName::intern(self.body.binding_idx(*var).name.as_str());
                        if self.by_ref_params.contains(&var_key) {
                            state.kill_module_vars(live_env, self.module_var_scopes);
                        }
                        state.kill_var(var_key, live_env);
                        let body_effects = self.compound_effects(stmt_idx, loop_body, live_env);
                        body_effects.apply(state, live_env, self.module_var_scopes);
                        let mut body_state = state.clone();
                        self.analyze_stmts(loop_body, scope, live_env, &mut body_state);
                    } else {
                        let mut body_state = FlowState::default();
                        let body_live = self.analyze_stmts(
                            loop_body,
                            scope,
                            EnvScope::empty(),
                            &mut body_state,
                        );
                        if !body_live.is_dead() {
                            live_env = body_live;
                            state.vars.clear();
                        }
                    }
                }
                Stmt::ForEach { var, collection, body: loop_body } => {
                    if !live_env.is_dead() {
                        self.walk_expr(*collection, live_env, state);
                        let var_key = NormName::intern(self.body.binding_idx(*var).name.as_str());
                        if self.by_ref_params.contains(&var_key) {
                            state.kill_module_vars(live_env, self.module_var_scopes);
                        }
                        state.kill_var(var_key, live_env);
                        let body_effects = self.compound_effects(stmt_idx, loop_body, live_env);
                        body_effects.apply(state, live_env, self.module_var_scopes);
                        let mut body_state = state.clone();
                        self.analyze_stmts(loop_body, scope, live_env, &mut body_state);
                    } else {
                        let mut body_state = FlowState::default();
                        let body_live = self.analyze_stmts(
                            loop_body,
                            scope,
                            EnvScope::empty(),
                            &mut body_state,
                        );
                        if !body_live.is_dead() {
                            live_env = body_live;
                            state.vars.clear();
                        }
                    }
                }
                Stmt::Return { value } | Stmt::Raise { value } => {
                    if !live_env.is_dead() {
                        if let Some(expr) = value {
                            self.walk_expr(*expr, live_env, state);
                        }
                        live_env = EnvScope::empty();
                        state.vars.clear();
                    }
                }
                Stmt::Execute { expr } => {
                    if !live_env.is_dead() {
                        self.walk_expr(*expr, live_env, state);
                        state.kill_all(live_env);
                    }
                }
                Stmt::AddHandler { event, handler } | Stmt::RemoveHandler { event, handler } => {
                    if !live_env.is_dead() {
                        self.walk_expr(*event, live_env, state);
                        self.walk_expr(*handler, live_env, state);
                        state.kill_module_vars(live_env, self.module_var_scopes);
                    }
                }
                Stmt::Break | Stmt::Continue | Stmt::Goto(_) => {
                    live_env = EnvScope::empty();
                    state.vars.clear();
                }
                Stmt::Label(_) => {
                    live_env = scope.env;
                    state.vars.clear();
                }
                Stmt::VarDecl { .. } => {}
            }
        }
        live_env
    }
}

/// Flow- and preprocessor-aware common-module receiver bindings for one body.
///
/// Consumed by `call_graph` so each receiver `M` in `M.Method(...)` resolves to the unique
/// common module `M` can hold at that program point across its compiled environments (paths
/// holding `Неопределено` do not contradict that module because `Неопределено` has no
/// methods) — tracking local variables across `#Если` and control-flow joins while
/// invalidating on reassignment, by-ref call arguments, `Execute`/`Eval`, torn preprocessor
/// expressions, `Await`, and (only in environments overlapping a module-level `Перем`)
/// interprocedural calls and alias writes.
// shortcut: path-insensitive flow without condition narrowing (a call inside `Если М = Неопределено`
// still sees the joined module, matching unconditional module bindings) and whole-map clone per `If`
// branch (`O(|candidates| × branches)`), upgrade only if real corpora show false positives on
// guarded-undefined calls or dispatcher blowups.
pub(crate) struct CommonModuleBindings {
    resolved_exprs: FxHashMap<ExprIdx, Name>,
}

impl CommonModuleBindings {
    pub(crate) fn for_body(
        body: &Body,
        method_env: EnvScope,
        module_var_scopes: &FxHashMap<NormName, EnvScope>,
    ) -> Self {
        if method_env.is_dead() {
            return Self { resolved_exprs: FxHashMap::default() };
        }
        let base_scope = PreprocScope::from_env(method_env);
        let mut scan = BodyScan::default();
        scan_stmts(body, body.body_stmts_typed(), &base_scope, &mut scan);
        if scan.candidates.is_empty() {
            return Self { resolved_exprs: FxHashMap::default() };
        }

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

        let mut ctx = FlowContext {
            body,
            module_var_scopes,
            local_shadows: &scan.local_shadows,
            param_shadows: &param_shadows,
            by_ref_params: &by_ref_params,
            candidates: &scan.candidates,
            effects_cache: FxHashMap::default(),
            resolved_exprs: FxHashMap::default(),
        };
        let mut state = FlowState::default();
        ctx.analyze_stmts(body.body_stmts_typed(), &base_scope, method_env, &mut state);
        Self { resolved_exprs: ctx.resolved_exprs }
    }

    /// Resolve receiver expression `expr` to the unique common module it can hold at that
    /// call site (treating `Неопределено` paths as neutral), if any.
    pub(crate) fn resolve(&self, expr: ExprIdx) -> Option<&Name> {
        self.resolved_exprs.get(&expr)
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
    let base_scope = PreprocScope::from_env(EnvScope::all());
    let mut scan = BodyScan::default();
    scan_stmts(body, body.body_stmts_typed(), &base_scope, &mut scan);
    if scan.candidates.is_empty() {
        return FxHashMap::default();
    }

    let mut param_shadows: FxHashSet<NormName> = FxHashSet::default();
    for param in body.params() {
        param_shadows.insert(NormName::intern(body.binding(param).name.as_str()));
    }
    let mut excluded: FxHashSet<NormName> = param_shadows.clone();
    excluded.extend(scan.loop_vars.iter().copied());

    let owner_shadow_env = |owner: &Name, scope: &PreprocScope| -> EnvScope {
        let key = NormName::intern(owner.as_str());
        if param_shadows.contains(&key) {
            return scope.env;
        }
        scan.local_shadows
            .get(&key)
            .map_or(EnvScope::empty(), |local_set| local_set.shadowed_env_at(scope))
    };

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
                common_module_call_owner_and_target(body, value).and_then(|(_, owner, target)| {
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
        return acc
            .into_iter()
            .filter_map(|(k, b)| match b {
                FlatBinding::Module(m, _) => Some((k.as_str().to_string(), m)),
                FlatBinding::Poisoned => None,
            })
            .collect();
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
        let Some((_, owner, target)) = common_module_call_owner_and_target(body, value) else {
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
    entries
        .into_iter()
        .filter_map(|(key, assigns)| {
            resolve_in_scope(&assigns, &base_scope).cloned().map(|m| (key.as_str().to_string(), m))
        })
        .collect()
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
                    if matches!(body.expr_idx(*base), Expr::Path(_)) {
                        if let Some(module) = resolved.resolve(*base) {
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

    #[test]
    fn local_binding_survives_disjoint_module_var_control_flow_and_separate_preproc_blocks() {
        // Two separate `#If Server` blocks when `Var M` is only in `ThinClient`.
        let split_blocks = resolved_call_receivers(
            "#If ThinClient Then\n\
             Var M;\n\
             #EndIf\n\
             Procedure Run()\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Audit\");\n\
             #EndIf\n\
             #If Server Then\n\
                 M.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(split_blocks, vec![("Audit".to_string(), "Save".to_string())]);

        // Unrelated `If`, call, and `Try` do not kill a local variable in `#If Server`.
        let local_survives = resolved_call_receivers(
            "#If ThinClient Then\n\
             Var M;\n\
             #EndIf\n\
             Procedure Run(Flag)\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 If Flag Then\n\
                     X = 1;\n\
                 EndIf;\n\
                 OtherProc();\n\
                 Try\n\
                     Y = 2;\n\
                 Except\n\
                 EndTry;\n\
                 M.Save();\n\
             #EndIf\n\
             EndProcedure",
        );
        assert_eq!(local_survives, vec![("Audit".to_string(), "Save".to_string())]);
    }

    #[test]
    fn by_ref_loop_iterator_and_multi_arg_raise_invalidate_bindings() {
        // `For Each P In Items` where `P` is a by-ref parameter can overwrite `Var M`.
        let by_ref_loop = resolved_call_receivers(
            "Var M;\n\
             Procedure Run(P, Val Items)\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 For Each P In Items Do\n\
                     Break;\n\
                 EndDo;\n\
                 M.Save();\n\
             EndProcedure\n",
        );
        assert!(by_ref_loop.is_empty(), "by-ref ForEach iterator must kill Var M: {by_ref_loop:?}");

        // Multi-argument `Raise(...)` drops args 2..N in HIR, so `except` must not keep `M`.
        let raise_in_try = resolved_call_receivers(
            "Перем М;\n\
             Процедура Тест()\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"Аудит\");\n\
                 Попытка\n\
                     ВызватьИсключение(\"Сбой\", СменитьМодуль());\n\
                 Исключение\n\
                     М.Записать();\n\
                 КонецПопытки;\n\
             КонецПроцедуры\n",
        );
        assert!(
            raise_in_try.is_empty(),
            "Raise inside Try must invalidate bindings entering Except: {raise_in_try:?}"
        );

        // Single-argument literal `Raise` inside `Try` preserves local bindings in `Except`.
        let literal_raise = resolved_call_receivers(
            "Процедура Тест()\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"ПривилегМодуль\");\n\
                 Попытка\n\
                     ВызватьИсключение \"Сбой\";\n\
                 Исключение\n\
                     М.Метод();\n\
                 КонецПопытки;\n\
             КонецПроцедуры\n",
        );
        assert_eq!(literal_raise, vec![("ПривилегМодуль".to_string(), "Метод".to_string())]);

        // Wide `If/ElsIf` dispatcher with distinct modules merges in linear time.
        let mut wide = String::from("Procedure Run(K)\n");
        for i in 0..1000 {
            let kw = if i == 0 { "If" } else { "ElsIf" };
            wide.push_str(&format!(
                "{kw} K = {i} Then\n    M = Common.CommonModule(\"Module{i}\");\n"
            ));
        }
        wide.push_str("EndIf;\nM.Save();\nEndProcedure\n");
        assert!(resolved_call_receivers(&wide).is_empty());

        // Wide `If/ElsIf` where branch 0 binds 1000 vars and branches 1..=1000 return on Server
        // merges in linear time while preserving the Server bindings.
        let mut partial_wide = String::from("Procedure Run(K)\nIf K = 0 Then\n");
        for i in 0..1000 {
            partial_wide.push_str(&format!("    M{i} = Common.CommonModule(\"Audit\");\n"));
        }
        for i in 1..=1000 {
            partial_wide.push_str(&format!(
                "ElsIf K = {i} Then\n#If Server Then\n    Return;\n#EndIf\n    X = {i};\n"
            ));
        }
        partial_wide.push_str(
            "Else\n    Return;\nEndIf;\n#If Server Then\n    M0.Save();\n#EndIf\nEndProcedure\n",
        );
        assert_eq!(
            resolved_call_receivers(&partial_wide),
            vec![("Audit".to_string(), "Save".to_string())]
        );
    }

    #[test]
    fn undefined_is_neutral_when_paths_join() {
        for src in [
            // Declared empty, bound on one path, checked before the call.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 Если М <> Неопределено Тогда\n\
                     М.Метод();\n\
                 КонецЕсли;\n\
             КонецПроцедуры\n",
            // Reset in `Иначе`.
            "Процедура Тест(Есть)\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Иначе\n\
                     М = Неопределено;\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Reset in `Исключение`.
            "Процедура Тест(Есть)\n\
                 Попытка\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Исключение\n\
                     М = Неопределено;\n\
                 КонецПопытки;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Same module on two paths, `Неопределено` on the third.
            "Процедура Тест(Есть)\n\
                 Если Есть = 1 Тогда\n\
                     М = Неопределено;\n\
                 ИначеЕсли Есть = 2 Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Иначе\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Reset in a loop body: the next iteration holds the module or nothing.
            "Процедура Тест(Есть)\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Пока Есть Цикл\n\
                     М.Метод();\n\
                     М = Неопределено;\n\
                 КонецЦикла;\n\
             КонецПроцедуры\n",
            // Reset inside `Попытка`, call in `Исключение`.
            "Процедура Тест(Есть)\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Попытка\n\
                     М = Неопределено;\n\
                 Исключение\n\
                     М.Метод();\n\
                 КонецПопытки;\n\
             КонецПроцедуры\n",
            // Sibling `#Если` arms.
            "Процедура Тест(Есть)\n\
                 #Если Сервер Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 #Иначе\n\
                     М = Неопределено;\n\
                 #КонецЕсли\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
        ] {
            assert_eq!(
                resolved_call_receivers(src),
                vec![("Утилиты".to_string(), "Метод".to_string())],
                "{src}"
            );
        }
        for src in [
            // Declared empty, bound on one path.
            "Procedure Run(Flag)\n\
                 M = Undefined;\n\
                 If Flag Then\n\
                     M = Common.CommonModule(\"Utilities\");\n\
                 EndIf;\n\
                 If M <> Undefined Then\n\
                     M.Method();\n\
                 EndIf;\n\
             EndProcedure\n",
            // Bound under `#If` only.
            "Procedure Run(Flag)\n\
                 M = Undefined;\n\
                 #If Server Then\n\
                     M = Common.CommonModule(\"Utilities\");\n\
                 #EndIf\n\
                 M.Method();\n\
             EndProcedure\n",
            // Unmodelled `#If`: both arms cover the same environments.
            "Procedure Run(Flag)\n\
                 #If Windows Then\n\
                     M = Common.CommonModule(\"Utilities\");\n\
                 #Else\n\
                     M = Undefined;\n\
                 #EndIf\n\
                 M.Method();\n\
             EndProcedure\n",
        ] {
            assert_eq!(
                resolved_call_receivers(src),
                vec![("Utilities".to_string(), "Method".to_string())],
                "{src}"
            );
        }
    }

    #[test]
    fn undefined_does_not_hide_an_unknown_or_conflicting_receiver() {
        for src in [
            // Called while still `Неопределено`.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 М.Метод();\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
             КонецПроцедуры\n",
            // Reset right before the call.
            "Процедура Тест(Есть)\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 М = Неопределено;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Different modules, `Неопределено` on the third path.
            "Процедура Тест(Есть)\n\
                 Если Есть = 1 Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 ИначеЕсли Есть = 2 Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Другой\");\n\
                 Иначе\n\
                     М = Неопределено;\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // `Неопределено` on the first path, different modules on the later ones.
            "Процедура Тест(Есть)\n\
                 Если Есть = 1 Тогда\n\
                     М = Неопределено;\n\
                 ИначеЕсли Есть = 2 Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Иначе\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Другой\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Never assigned on the other path: unknown, not `Неопределено`.
            "Процедура Тест(Есть)\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Another value on the other path.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Иначе\n\
                     М = 1;\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Another value on the other path, which binds a different variable instead.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 Иначе\n\
                     М = 1;\n\
                     Н = ОбщегоНазначения.ОбщийМодуль(\"Другой\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Parameter.
            "Процедура Тест(М, Есть)\n\
                 М = Неопределено;\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // `Выполнить` may assign anything.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Выполнить(\"Заполнить(М)\");\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // By-ref argument.
            "Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Заполнить(М);\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Loop variable.
            "Процедура Тест(Есть, Список)\n\
                 М = Неопределено;\n\
                 Для Каждого М Из Список Цикл\n\
                     Прервать;\n\
                 КонецЦикла;\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Module variable, may be rewritten by any call.
            "Перем М;\n\
             Процедура Тест(Есть)\n\
                 М = Неопределено;\n\
                 Заполнить();\n\
                 Если Есть Тогда\n\
                     М = ОбщегоНазначения.ОбщийМодуль(\"Утилиты\");\n\
                 КонецЕсли;\n\
                 М.Метод();\n\
             КонецПроцедуры\n",
            // Different modules in `#If` arms.
            "Procedure Run(Flag)\n\
                 M = Undefined;\n\
                 #If Server Then\n\
                     M = Common.CommonModule(\"Utilities\");\n\
                 #Else\n\
                     M = Common.CommonModule(\"Other\");\n\
                 #EndIf\n\
                 M.Method();\n\
             EndProcedure\n",
            // Another value in the other `#If` arm.
            "Procedure Run(Flag)\n\
                 #If Server Then\n\
                     M = Common.CommonModule(\"Utilities\");\n\
                 #Else\n\
                     M = Flag;\n\
                 #EndIf\n\
                 M.Method();\n\
             EndProcedure\n",
        ] {
            let resolved = resolved_call_receivers(src);
            assert!(resolved.is_empty(), "must stay unbound, got {resolved:?} for:\n{src}");
        }
    }
}
