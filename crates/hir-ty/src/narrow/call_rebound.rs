//! Pure platform global allowlist and call-rebinding discovery for narrowing.

use hir_def::body::Body;
use hir_def::hir::Expr;
use hir_def::{ExprId, IdConversion, Name};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::db::HirDatabase;

use super::{fold_name, is_unshadowed_guard_call, ExprIdx, StmtIdx};

/// Pure state-free platform global functions (canonical Russian names in `bsl-platform`) that
/// cannot execute arbitrary BSL callbacks or mutate caller-owned module variables.
pub(crate) fn is_pure_state_free_platform_global(canonical_name: &str) -> bool {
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
pub(super) struct CallRebound {
    /// Per statement, for the expressions a statement evaluates itself.
    pub(super) stmts: FxHashMap<StmtIdx, Box<[Name]>>,
    /// Per header expression: the condition of `Если`, `ИначеЕсли` and `Пока`, the bounds of
    /// `Для`, the collection of `Для Каждого`.
    pub(super) headers: FxHashMap<ExprIdx, Box<[Name]>>,
    /// Per call expression, argument-rebound names for intra-expression invalidation.
    pub(super) arg_calls: FxHashMap<ExprIdx, Vec<Name>>,
    /// Per CFG vertex, non-constructor/non-guard calls that invalidate narrowed module variables
    /// (resolved per compilation-environment class in `NarrowSolution::new`).
    pub(super) module_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    /// Statements containing a non-constructor, non-guard call or `Выполнить`.
    pub(super) module_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a non-constructor, non-guard call.
    pub(super) module_mutating_headers: FxHashSet<ExprIdx>,
    /// Per CFG vertex, calls that may mutate module/caller state for `not_undefined` facts
    /// (excludes constructors, unshadowed guard built-ins, and pure state-free platform globals).
    pub(super) not_undefined_mutating_calls: FxHashMap<cfg::NodeIndex, Vec<ExprIdx>>,
    /// Statements containing `Выполнить` or a call that may invalidate `not_undefined` on
    /// module variables / by-ref parameters.
    pub(super) not_undefined_mutating_stmts: FxHashSet<StmtIdx>,
    /// Header expressions containing a call that may invalidate `not_undefined` on module
    /// variables / by-ref parameters.
    pub(super) not_undefined_mutating_headers: FxHashSet<ExprIdx>,
}

/// The names a call in each evaluation point, or `Выполнить`, may write back.
///
/// The verdict is `possible_writes::rebinding`, the one inference and the argument diagnostics
/// ask: a `Знач` parameter and a constructor argument are not writes. For module-level `Перем`
/// variables, any non-constructor, non-guard call can overwrite narrowed module state; for
/// `not_undefined` facts on module variables and by-reference parameters, pure state-free
/// platform globals are additionally exempted.
#[allow(clippy::too_many_arguments, reason = "each argument is a separate source of rebinding")]
pub(super) fn call_rebound_names(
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
