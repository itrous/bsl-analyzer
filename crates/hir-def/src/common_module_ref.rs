//! Syntactic resolution of `Переменная = ОбщегоНазначения[Клиент].ОбщийМодуль("Имя")`
//! and of its English spellings, `Variable = Common[Use][Client].CommonModule("Name")`.
//!
//! The call graph (`call_graph`) and type inference (`hir-ty`) both need to attribute
//! `Переменная.Метод(...)` to the common module the variable was bound to. That binding
//! is decidable purely syntactically (a string literal plus the assignment target), with
//! no type information, so it lives here once and is consumed by both — avoiding the
//! parallel resolvers that drift apart.

use cfg_types::{ExprId, IdConversion};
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

/// Compile-time environment slice of a statement inside nested `#Если` directives.
#[derive(Clone)]
struct PreprocScope {
    server_true: EnvFlags,
    server_false: EnvFlags,
    mobile: u8,
    /// `(preproc_stmt, branch_index)` ancestors from outermost to innermost.
    /// Empty outside `#Если` (no heap allocation on the common path).
    branches: Vec<(StmtIdx, usize)>,
}

impl PreprocScope {
    fn all() -> Self {
        Self {
            server_true: EnvFlags::ALL,
            server_false: EnvFlags::ALL,
            mobile: MOBILE_ALL,
            branches: Vec::new(),
        }
    }

    fn is_dead(&self) -> bool {
        self.server_true.is_empty() && self.server_false.is_empty() && self.mobile == 0
    }

    fn with_branch(
        &self,
        stmt: StmtIdx,
        branch: usize,
        server_true: EnvFlags,
        server_false: EnvFlags,
        mobile: u8,
    ) -> Self {
        let mut branches = Vec::with_capacity(self.branches.len() + 1);
        branches.extend_from_slice(&self.branches);
        branches.push((stmt, branch));
        Self { server_true, server_false, mobile, branches }
    }

    fn may_overlap(&self, other: &Self) -> bool {
        for &(stmt, branch) in &self.branches {
            if other.branches.iter().any(|&(o_stmt, o_branch)| o_stmt == stmt && o_branch != branch)
            {
                return false;
            }
        }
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

    /// Whether every compilation where `use_scope` is active is guaranteed to also compile
    /// `self` (an assignment inside a `#Если` branch covers uses inside that same branch,
    /// not uses outside it or in a sibling branch).
    fn covers(&self, use_scope: &Self) -> bool {
        self.branches.iter().all(|b| use_scope.branches.contains(b))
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
    if body.is_torn_expression(ExprId::from_idx(value)) {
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
    {
        return None;
    }
    let Expr::Field { base, field } = body.expr_idx(*callee) else {
        return None;
    };
    if body.is_torn_expression(ExprId::from_idx(*base)) {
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

struct BodyScan<'a> {
    local_shadows: FxHashMap<String, Vec<PreprocScope>>,
    loop_vars: FxHashSet<String>,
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
    match body.expr_idx(expr_idx) {
        Expr::Missing | Expr::Literal(_) | Expr::Path(_) => {}
        Expr::BinaryOp { lhs, rhs, .. } => {
            record_expr_scopes(body, *lhs, scope, out);
            record_expr_scopes(body, *rhs, scope, out);
        }
        Expr::UnaryOp { expr, .. } | Expr::Await { expr } => {
            record_expr_scopes(body, *expr, scope, out);
        }
        Expr::Ternary { condition, then_expr, else_expr } => {
            record_expr_scopes(body, *condition, scope, out);
            record_expr_scopes(body, *then_expr, scope, out);
            record_expr_scopes(body, *else_expr, scope, out);
        }
        Expr::Call { callee, args } => {
            record_expr_scopes(body, *callee, scope, out);
            for &arg in args.iter() {
                record_expr_scopes(body, arg, scope, out);
            }
        }
        Expr::MethodCall { receiver, args, .. } => {
            record_expr_scopes(body, *receiver, scope, out);
            for &arg in args.iter() {
                record_expr_scopes(body, arg, scope, out);
            }
        }
        Expr::Index { base, index } => {
            record_expr_scopes(body, *base, scope, out);
            record_expr_scopes(body, *index, scope, out);
        }
        Expr::Field { base, .. } => {
            record_expr_scopes(body, *base, scope, out);
        }
        Expr::New { args, .. } | Expr::Array(args) => {
            for &arg in args.iter() {
                record_expr_scopes(body, arg, scope, out);
            }
        }
    }
}

fn scan_stmts<'a>(
    body: &'a Body,
    stmts: &[StmtIdx],
    scope: &PreprocScope,
    record_exprs: bool,
    scan: &mut BodyScan<'a>,
) {
    let record = |expr_idx: ExprIdx, out: &mut FxHashMap<ExprIdx, PreprocScope>| {
        if record_exprs && !scope.branches.is_empty() {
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
                    let key = body.binding_idx(binding).name.as_str().fold_lower();
                    scan.local_shadows.entry(key).or_default().push(scope.clone());
                }
            }
            Stmt::Assign { target, value } => {
                record(*target, &mut scan.expr_scopes);
                record(*value, &mut scan.expr_scopes);
                if let Some((indexed, name)) = assignment_target_base(body, *target) {
                    let key = name.as_str().fold_lower();
                    scan.local_shadows.entry(key).or_default().push(scope.clone());
                    scan.assigns.push((indexed, name, *value, scope.clone()));
                }
            }
            Stmt::If(if_stmt) => {
                record(if_stmt.condition, &mut scan.expr_scopes);
                scan_stmts(body, &if_stmt.then_branch, scope, record_exprs, scan);
                for (cond, branch) in if_stmt.elsif_branches.iter() {
                    record(*cond, &mut scan.expr_scopes);
                    scan_stmts(body, branch, scope, record_exprs, scan);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    scan_stmts(body, branch, scope, record_exprs, scan);
                }
            }
            Stmt::PreprocIf(preproc) => {
                let mut rem_st = scope.server_true;
                let mut rem_sf = scope.server_false;
                let mut rem_mob = scope.mobile;

                let st = preproc.condition.possible_branch_in_mode(&mut rem_st, true);
                let sf = preproc.condition.possible_branch_in_mode(&mut rem_sf, false);
                let mob = narrow_mobile(&preproc.condition, &mut rem_mob);
                let then_scope = scope.with_branch(stmt_idx, 0, st, sf, mob);
                scan_stmts(body, &preproc.then_branch, &then_scope, record_exprs, scan);

                for (idx, (_, _, branch)) in preproc.elsif_branches.iter().enumerate() {
                    let (st, sf, mob) = match preproc.elsif_conditions.get(idx) {
                        Some(cond) => (
                            cond.possible_branch_in_mode(&mut rem_st, true),
                            cond.possible_branch_in_mode(&mut rem_sf, false),
                            narrow_mobile(cond, &mut rem_mob),
                        ),
                        None => (rem_st, rem_sf, rem_mob),
                    };
                    let elsif_scope = scope.with_branch(stmt_idx, idx + 1, st, sf, mob);
                    scan_stmts(body, branch, &elsif_scope, record_exprs, scan);
                }

                if let Some(branch) = &preproc.else_branch {
                    let else_idx = preproc.elsif_branches.len() + 1;
                    let else_scope = scope.with_branch(stmt_idx, else_idx, rem_st, rem_sf, rem_mob);
                    scan_stmts(body, branch, &else_scope, record_exprs, scan);
                }
            }
            Stmt::While { condition, body: loop_body } => {
                record(*condition, &mut scan.expr_scopes);
                scan_stmts(body, loop_body, scope, record_exprs, scan);
            }
            Stmt::For { var, from, to, body: loop_body } => {
                record(*from, &mut scan.expr_scopes);
                record(*to, &mut scan.expr_scopes);
                let key = body.binding_idx(*var).name.as_str().fold_lower();
                scan.loop_vars.insert(key.clone());
                scan.local_shadows.entry(key).or_default().push(scope.clone());
                scan_stmts(body, loop_body, scope, record_exprs, scan);
            }
            Stmt::ForEach { var, collection, body: loop_body } => {
                record(*collection, &mut scan.expr_scopes);
                let key = body.binding_idx(*var).name.as_str().fold_lower();
                scan.loop_vars.insert(key.clone());
                scan.local_shadows.entry(key).or_default().push(scope.clone());
                scan_stmts(body, loop_body, scope, record_exprs, scan);
            }
            Stmt::Try { body: try_body, except } => {
                scan_stmts(body, try_body, scope, record_exprs, scan);
                scan_stmts(body, except, scope, record_exprs, scan);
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

/// Preprocessor-aware common-module variable bindings for one body.
///
/// Consumed by `call_graph` so a binding made inside one `#Если` branch applies only to
/// receivers compiled under that branch, never replacing a direct module call in a sibling
/// or outer branch.
pub(crate) struct CommonModuleBindings {
    /// Per `fold_lower` variable name: each assignment's `(scope, Option<module_name>)`
    /// where `None` represents a poisoning write. Excluded variables are absent.
    entries: FxHashMap<String, Vec<(PreprocScope, Option<Name>)>>,
    /// Expression scopes inside `#Если` branches; empty when the body has no `#Если`.
    expr_scopes: FxHashMap<ExprIdx, PreprocScope>,
}

impl CommonModuleBindings {
    pub(crate) fn for_body(body: &Body, outer_shadows: &FxHashSet<String>) -> Self {
        Self::build(body, outer_shadows, true)
    }

    fn build(body: &Body, outer_shadows: &FxHashSet<String>, record_exprs: bool) -> Self {
        let mut scan = BodyScan {
            local_shadows: FxHashMap::default(),
            loop_vars: FxHashSet::default(),
            assigns: Vec::new(),
            expr_scopes: FxHashMap::default(),
        };
        scan_stmts(body, body.body_stmts_typed(), &PreprocScope::all(), record_exprs, &mut scan);

        let param_shadows: FxHashSet<String> =
            body.params().map(|param| body.binding(param).name.as_str().fold_lower()).collect();

        let mut excluded: FxHashSet<String> = param_shadows.clone();
        excluded.extend(outer_shadows.iter().cloned());
        excluded.extend(scan.loop_vars.iter().cloned());

        let owner_is_shadowed = |owner: &Name, scope: &PreprocScope| -> bool {
            let key = owner.as_str().fold_lower();
            if param_shadows.contains(&key) || outer_shadows.contains(&key) {
                return true;
            }
            scan.local_shadows
                .get(&key)
                .is_some_and(|scopes| scopes.iter().any(|shadow| shadow.may_overlap(scope)))
        };

        let mut entries: FxHashMap<String, Vec<(PreprocScope, Option<Name>)>> =
            FxHashMap::default();
        for (indexed, var, value, scope) in scan.assigns {
            let key = var.as_str().fold_lower();
            if excluded.contains(&key) {
                continue;
            }
            let resolved = if indexed {
                None
            } else {
                common_module_call_owner_and_target(body, value).and_then(|(owner, target)| {
                    (!owner_is_shadowed(owner, &scope)).then_some(target)
                })
            };
            entries.entry(key).or_default().push((scope, resolved));
        }

        Self { entries, expr_scopes: scan.expr_scopes }
    }

    /// Resolve `var_lower` at receiver expression `expr`, returning the unambiguously bound
    /// common module in `expr`'s preprocessor scope, if any.
    pub(crate) fn resolve(&self, expr: ExprIdx, var_lower: &str) -> Option<&Name> {
        let assigns = self.entries.get(var_lower)?;
        let default_scope = PreprocScope::all();
        let use_scope = self.expr_scopes.get(&expr).unwrap_or(&default_scope);

        let mut bound: Option<&Name> = None;
        let mut covered = false;
        for (assign_scope, target) in assigns {
            if !assign_scope.may_overlap(use_scope) {
                continue;
            }
            let module = target.as_ref()?;
            match bound {
                None => bound = Some(module),
                Some(prev) if prev.as_str().fold_lower() == module.as_str().fold_lower() => {}
                Some(_) => return None,
            }
            if assign_scope.covers(use_scope) {
                covered = true;
            }
        }
        covered.then_some(bound?)
    }
}

/// Per-body map `var(lowercased) → common-module name`.
///
/// Soundness is conservative — a variable binds to module `M` only when it unambiguously
/// holds that module wherever it holds a usable value:
/// - **every** `Stmt::Assign` to it resolves to the same `M` through an unshadowed library
///   owner; any other assignment (including an indexed write, a shadowed owner, or a
///   different module) poisons it;
/// - it is **not a parameter** (a parameter carries an incoming value, so a use before the
///   reassignment, or on a branch where the reassignment did not run, would be wrong);
/// - it is **not a loop variable** (`Для`/`Для Каждого` rebind it to an element/counter
///   outside the `Stmt::Assign` channel).
///
/// The rule is flow-insensitive but the excluded categories remove the cases where a
/// flow-sensitive value would differ from `M`. A pure local that is only ever assigned the
/// same module is `M` whenever it is usable, so substituting `M` at every use is safe.
pub fn common_module_var_bindings(body: &Body) -> FxHashMap<String, Name> {
    let bindings = CommonModuleBindings::build(body, &FxHashSet::default(), false);
    bindings
        .entries
        .into_iter()
        .filter_map(|(key, assigns)| {
            let mut bound: Option<Name> = None;
            for (_, target) in assigns {
                let module = target?;
                match &bound {
                    None => bound = Some(module),
                    Some(prev) if prev.as_str().fold_lower() == module.as_str().fold_lower() => {}
                    Some(_) => return None,
                }
            }
            bound.map(|module| (key, module))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(src: &str) -> Vec<(String, String)> {
        let parse = parser::parse(src);
        let module_bodies = crate::ModuleBodies::from_parse(&parse);
        let outer: FxHashSet<String> =
            module_bodies.unconditional_module_vars().iter().cloned().collect();
        let (_, lower_result) = module_bodies.iter_lower_results().next().expect("one method body");
        let built = CommonModuleBindings::build(lower_result.body(), &outer, false);
        let mut v: Vec<(String, String)> = built
            .entries
            .into_iter()
            .filter_map(|(k, assigns)| {
                let mut bound: Option<Name> = None;
                for (_, target) in assigns {
                    let module = target?;
                    match &bound {
                        None => bound = Some(module),
                        Some(prev)
                            if prev.as_str().fold_lower() == module.as_str().fold_lower() => {}
                        Some(_) => return None,
                    }
                }
                bound.map(|m| (k, m.as_str().to_string()))
            })
            .collect();
        v.sort();
        v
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
            "Var Common;\nProcedure Test()\n    M = Common.CommonModule(\"Utilities\");\n    M.Method();\nEndProcedure",
        ] {
            let v = bindings(src);
            assert!(v.is_empty(), "a shadowed owner must not bind, got {v:?} for:\n{src}");
        }
    }

    #[test]
    fn conditional_module_var_does_not_shadow_other_compilation() {
        let v = bindings(
            "#Если ТонкийКлиент Тогда\n\
             Перем ОбщегоНазначения;\n\
             #КонецЕсли\n\
             Процедура Тест()\n\
             #Если Сервер Тогда\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"ПривилегМодуль\");\n\
                 М.Метод();\n\
             #КонецЕсли\n\
             КонецПроцедуры",
        );
        assert_eq!(v, vec![("м".to_string(), "ПривилегМодуль".to_string())]);
    }

    #[test]
    fn shadow_in_disjoint_preproc_branch_does_not_block_other_branch() {
        let v = bindings(
            "Процедура Тест()\n\
             #Если Сервер Тогда\n\
                 М = ОбщегоНазначения.ОбщийМодуль(\"ПривилегМодуль\");\n\
                 М.Метод();\n\
             #Иначе\n\
                 ОбщегоНазначения = Новый Структура;\n\
             #КонецЕсли\n\
             КонецПроцедуры",
        );
        assert_eq!(v, vec![("м".to_string(), "ПривилегМодуль".to_string())]);

        // `Server` and `ThinClient` are mutually exclusive even across separate `#If` blocks,
        // whereas `Server` and `Client` overlap in a file-mode thick client.
        let v_separate = bindings(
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
        assert_eq!(v_separate, vec![("m".to_string(), "Utilities".to_string())]);
    }

    #[test]
    fn shadow_in_overlapping_preproc_branch_blocks_binding() {
        for src in [
            "Procedure Test()\n\
             #If Server Then\n\
                 Common = New Structure;\n\
             #EndIf\n\
             M = Common.CommonModule(\"Utilities\");\n\
             M.Method();\n\
             EndProcedure",
            // File-mode thick client compiles both `Server` and `Client` simultaneously.
            "Procedure Test()\n\
             #If Server Then\n\
                 M = Common.CommonModule(\"Utilities\");\n\
                 M.Method();\n\
             #EndIf\n\
             #If Client Then\n\
                 Common = New Structure;\n\
             #EndIf\n\
             EndProcedure",
        ] {
            let v = bindings(src);
            assert!(
                v.is_empty(),
                "an overlapping preprocessor shadow must block binding, got {v:?} for:\n{src}"
            );
        }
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
}
