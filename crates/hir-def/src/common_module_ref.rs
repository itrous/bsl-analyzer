//! Syntactic resolution of `Переменная = ОбщегоНазначения[Клиент].ОбщийМодуль("Имя")`
//! and of its English spellings, `Variable = Common[Use][Client].CommonModule("Name")`.
//!
//! The call graph (`call_graph`) and type inference (`hir-ty`) both need to attribute
//! `Переменная.Метод(...)` to the common module the variable was bound to. That binding
//! is decidable purely syntactically (a string literal plus the assignment target), with
//! no type information, so it lives here once and is consumed by both — avoiding the
//! parallel resolvers that drift apart.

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
/// rejected.
///
/// This matches the call syntax alone; local/module shadowing of the owner name is enforced
/// by [`common_module_var_bindings`] and [`common_module_var_bindings_with_shadows`].
pub fn common_module_call_target(body: &Body, value: ExprIdx) -> Option<Name> {
    let (_, target) = common_module_call_owner_and_target(body, value)?;
    Some(target)
}

fn common_module_call_owner_and_target(body: &Body, value: ExprIdx) -> Option<(&Name, Name)> {
    let Expr::Call { callee, args } = body.expr_idx(value) else {
        return None;
    };
    let [first_arg] = args.as_ref() else {
        return None;
    };
    let Expr::Field { base, field } = body.expr_idx(*callee) else {
        return None;
    };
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
    local_shadows: FxHashMap<NormName, Vec<PreprocScope>>,
    loop_vars: FxHashSet<NormName>,
    assigns: Vec<(bool, &'a Name, ExprIdx, PreprocScope)>,
}

fn scan_stmts<'a>(
    body: &'a Body,
    stmts: &[StmtIdx],
    scope: &PreprocScope,
    scan: &mut BodyScan<'a>,
) {
    for &stmt_idx in stmts {
        match body.stmt_idx(stmt_idx) {
            Stmt::VarDecl { bindings } => {
                for &binding in bindings.iter() {
                    let key = NormName::intern(body.binding_idx(binding).name.as_str());
                    scan.local_shadows.entry(key).or_default().push(scope.clone());
                }
            }
            Stmt::Assign { target, value } => {
                if let Some((indexed, name)) = assignment_target_base(body, *target) {
                    let key = NormName::intern(name.as_str());
                    scan.local_shadows.entry(key).or_default().push(scope.clone());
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
                let mut rem_st = scope.server_true;
                let mut rem_sf = scope.server_false;
                let mut rem_mob = scope.mobile;

                let st = preproc.condition.possible_branch_in_mode(&mut rem_st, true);
                let sf = preproc.condition.possible_branch_in_mode(&mut rem_sf, false);
                let mob = narrow_mobile(&preproc.condition, &mut rem_mob);
                let then_scope = scope.with_branch(stmt_idx, 0, st, sf, mob);
                scan_stmts(body, &preproc.then_branch, &then_scope, scan);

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
                    scan_stmts(body, branch, &elsif_scope, scan);
                }

                if let Some(branch) = &preproc.else_branch {
                    let else_idx = preproc.elsif_branches.len() + 1;
                    let else_scope = scope.with_branch(stmt_idx, else_idx, rem_st, rem_sf, rem_mob);
                    scan_stmts(body, branch, &else_scope, scan);
                }
            }
            Stmt::While { body: loop_body, .. } => {
                scan_stmts(body, loop_body, scope, scan);
            }
            Stmt::For { var, body: loop_body, .. } | Stmt::ForEach { var, body: loop_body, .. } => {
                let key = NormName::intern(body.binding_idx(*var).name.as_str());
                scan.loop_vars.insert(key);
                scan.local_shadows.entry(key).or_default().push(scope.clone());
                scan_stmts(body, loop_body, scope, scan);
            }
            Stmt::Try { body: try_body, except } => {
                scan_stmts(body, try_body, scope, scan);
                scan_stmts(body, except, scope, scan);
            }
            _ => {}
        }
    }
}

/// Per-body map `var(lowercased) → common-module name`.
///
/// Soundness is conservative — a variable binds to module `M` only when it unambiguously
/// holds that module wherever it holds a usable value:
/// - **every** `Stmt::Assign` to it resolves to the same `M` through an unshadowed library
///   owner; any other assignment (including an indexed write, a shadowed owner, or a
///   different module) poisons it;
/// - it is **not a parameter** or **module variable** (carries an incoming value outside
///   this body);
/// - it is **not a loop variable** (`Для`/`Для Каждого` rebind it outside `Stmt::Assign`);
/// - it is **not passed bare as a call argument** (BSL passes parameters by reference unless
///   declared `Val`, which syntactic single-body analysis cannot prove).
pub fn common_module_var_bindings(body: &Body) -> FxHashMap<String, Name> {
    common_module_var_bindings_with_shadows(body, &FxHashSet::default())
}

/// Like [`common_module_var_bindings`], also treating `outer_shadows` (module-level `Var`
/// declarations) as shadowing both library owners and bound variable names.
pub fn common_module_var_bindings_with_shadows(
    body: &Body,
    outer_shadows: &FxHashSet<NormName>,
) -> FxHashMap<String, Name> {
    enum Binding {
        Module(Name),
        Poisoned,
    }

    let mut scan = BodyScan {
        local_shadows: FxHashMap::default(),
        loop_vars: FxHashSet::default(),
        assigns: Vec::new(),
    };
    scan_stmts(body, body.body_stmts_typed(), &PreprocScope::all(), &mut scan);

    let param_shadows: FxHashSet<NormName> =
        body.params().map(|param| NormName::intern(body.binding(param).name.as_str())).collect();

    // Variable names that may receive a value outside direct `Stmt::Assign`: parameters,
    // module variables, loop variables, and variables passed bare to a call (by-ref in BSL).
    let mut excluded: FxHashSet<NormName> = param_shadows.clone();
    excluded.extend(outer_shadows.iter().copied());
    excluded.extend(scan.loop_vars.iter().copied());
    for (_, expr) in body.exprs_iter() {
        let args = match expr {
            Expr::Call { args, .. } | Expr::MethodCall { args, .. } | Expr::New { args, .. } => {
                args
            }
            _ => continue,
        };
        for &arg in args.iter() {
            if let Expr::Path(name) = body.expr_idx(arg) {
                excluded.insert(NormName::intern(name.as_str()));
            }
        }
    }

    let owner_is_shadowed = |owner: &Name, scope: &PreprocScope| -> bool {
        let key = NormName::intern(owner.as_str());
        if param_shadows.contains(&key) || outer_shadows.contains(&key) {
            return true;
        }
        scan.local_shadows
            .get(&key)
            .is_some_and(|scopes| scopes.iter().any(|shadow| shadow.may_overlap(scope)))
    };

    let mut acc: FxHashMap<String, Binding> = FxHashMap::default();
    for (indexed, var, value, scope) in scan.assigns {
        let norm_var = NormName::intern(var.as_str());
        if excluded.contains(&norm_var) {
            continue;
        }
        let key = var.as_str().fold_lower();
        let resolved = if indexed {
            None
        } else {
            common_module_call_owner_and_target(body, value)
                .and_then(|(owner, target)| (!owner_is_shadowed(owner, &scope)).then_some(target))
        };
        match (acc.get(&key), resolved) {
            (Some(Binding::Poisoned), _) => {}
            (_, None) => {
                acc.insert(key, Binding::Poisoned);
            }
            (None, Some(module)) => {
                acc.insert(key, Binding::Module(module));
            }
            (Some(Binding::Module(prev)), Some(module)) => {
                if prev.as_str().fold_lower() != module.as_str().fold_lower() {
                    acc.insert(key, Binding::Poisoned);
                }
            }
        }
    }

    acc.into_iter()
        .filter_map(|(key, binding)| match binding {
            Binding::Module(module) => Some((key, module)),
            Binding::Poisoned => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bindings(src: &str) -> Vec<(String, String)> {
        let parse = parser::parse(src);
        let module_bodies = crate::ModuleBodies::from_parse(&parse);
        let outer: FxHashSet<NormName> =
            module_bodies.module_vars().iter().map(|v| NormName::intern(&v.name)).collect();
        let (_, lower_result) = module_bodies.iter_lower_results().next().expect("one method body");
        let mut v: Vec<(String, String)> =
            common_module_var_bindings_with_shadows(lower_result.body(), &outer)
                .into_iter()
                .map(|(k, m)| (k, m.as_str().to_string()))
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
    fn variable_passed_by_ref_is_not_bound() {
        let v = bindings(
            "Procedure Test()\n\
                 M = Common.CommonModule(\"Audit\");\n\
                 ResetTarget(M);\n\
                 M.Clear();\n\
             EndProcedure",
        );
        assert!(v.is_empty(), "a variable passed bare to a call may be overwritten by ref: {v:?}");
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
