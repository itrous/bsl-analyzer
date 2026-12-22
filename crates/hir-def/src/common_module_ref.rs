//! Syntactic resolution of `Переменная = ОбщегоНазначения[Клиент].ОбщийМодуль("Имя")`
//! and of its English spelling, `Variable = Common[Client].CommonModule("Name")`.
//!
//! The call graph (`call_graph`) and type inference (`hir-ty`) both need to attribute
//! `Переменная.Метод(...)` to the common module the variable was bound to. That binding
//! is decidable purely syntactically (a string literal plus the assignment target), with
//! no type information, so it lives here once and is consumed by both — avoiding the
//! parallel resolvers that drift apart.

use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

use crate::{
    body::Body,
    hir::{Expr, ExprIdx, Literal, Stmt},
    name::Name,
};

/// Whether `method` is the library function that returns a common module by its name.
///
/// The library ships in two script variants and names the function differently in each. It is
/// configuration code, not a platform member, so no bilingual platform table covers it.
pub fn is_common_module_accessor(method: &Name) -> bool {
    matches!(method.as_str().fold_lower().as_str(), "общиймодуль" | "commonmodule")
}

/// Whether `module` is a library module that declares [`is_common_module_accessor`].
fn is_common_module_accessor_owner(module: &Name) -> bool {
    matches!(
        module.as_str().fold_lower().as_str(),
        "общегоназначения" | "общегоназначенияклиент" | "common" | "commonclient"
    )
}

/// If `value` is `<ОбщегоНазначения|ОбщегоНазначенияКлиент>.ОбщийМодуль("Имя")` or
/// `<Common|CommonClient>.CommonModule("Name")` with a plain (non-dotted) string-literal argument, return that common-module name. The dotted
/// form `ОбщийМодуль("Справочники.Имя")` (a manager module) is intentionally rejected.
pub fn common_module_call_target(body: &Body, value: ExprIdx) -> Option<Name> {
    let Expr::Call { callee, args } = body.expr_idx(value) else {
        return None;
    };
    let first_arg = *args.first()?;
    let Expr::Field { base, field } = body.expr_idx(*callee) else {
        return None;
    };
    if !is_common_module_accessor(field) {
        return None;
    }
    let Expr::Path(base_name) = body.expr_idx(*base) else {
        return None;
    };
    if !is_common_module_accessor_owner(base_name) {
        return None;
    }
    let Expr::Literal(Literal::String(name_lit)) = body.expr_idx(first_arg) else {
        return None;
    };
    if name_lit.contains('.') {
        return None;
    }
    Some(Name::new(name_lit))
}

/// Per-body map `var(lowercased) → common-module name`.
///
/// Soundness is conservative — a variable binds to module `M` only when it unambiguously
/// holds that module wherever it holds a usable value:
/// - **every** `Stmt::Assign` to it resolves to the same `M`; any other assignment
///   (a non-`ОбщийМодуль` right-hand side, or a different module) poisons it;
/// - it is **not a parameter** (a parameter carries an incoming value, so a use before the
///   reassignment, or on a branch where the reassignment did not run, would be wrong);
/// - it is **not a loop variable** (`Для`/`Для Каждого` rebind it to an element/counter
///   outside the `Stmt::Assign` channel).
///
/// The rule is flow-insensitive but the excluded categories remove the cases where a
/// flow-sensitive value would differ from `M`. A pure local that is only ever assigned the
/// same module is `M` whenever it is usable, so substituting `M` at every use is safe.
pub fn common_module_var_bindings(body: &Body) -> FxHashMap<String, Name> {
    enum Binding {
        Module(Name),
        Poisoned,
    }

    // Variable names that carry a value outside the `Stmt::Assign` channel and must never
    // be treated as a bound module: procedure parameters and loop variables.
    let mut excluded: FxHashSet<String> = FxHashSet::default();
    for param in body.params() {
        excluded.insert(body.binding(param).name.as_str().fold_lower());
    }
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::For { var, .. } | Stmt::ForEach { var, .. } = stmt {
            excluded.insert(body.binding_idx(*var).name.as_str().fold_lower());
        }
    }

    let mut acc: FxHashMap<String, Binding> = FxHashMap::default();
    for (_, stmt) in body.stmts_iter() {
        let Stmt::Assign { target, value } = stmt else {
            continue;
        };
        let Expr::Path(var) = body.expr_idx(*target) else {
            continue;
        };
        let key = var.as_str().fold_lower();
        if excluded.contains(&key) {
            continue;
        }
        let resolved = common_module_call_target(body, *value);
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
        let (_, lower_result) = module_bodies.iter_lower_results().next().expect("one method body");
        let mut v: Vec<(String, String)> = common_module_var_bindings(lower_result.body())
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
        for (owner, module) in [("Common", "Utilities"), ("CommonClient", "UtilitiesClient")] {
            let v = bindings(&format!(
                "Procedure Test()\n    M = {owner}.CommonModule(\"{module}\");\n    M.Method();\nEndProcedure",
            ));
            assert_eq!(v, vec![("m".to_string(), module.to_string())], "{owner}");
        }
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
