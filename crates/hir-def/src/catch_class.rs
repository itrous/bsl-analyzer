use std::sync::Arc;

use crate::body::Body;
use crate::common_module_ref::{
    classify_global_reads, common_module_call_owner_and_target, CommonModuleBindings, EnvScope,
    GlobalReadState,
};
use crate::execution_env::{CompilationModes, ModeEnvs};
use crate::hir::{Expr, ExprIdx, Stmt, StmtIdx};
use crate::item_tree::AnnotationKind;
use crate::name::Name;
use crate::{MethodDecl, ModuleInterface, ModuleMetadata, StmtId};
use bsl_platform::security::{registry, Category};
use cfg_types::{ExprId, IdConversion};
use intern::NormName;
use rustc_hash::FxHashMap;
use stdx::case::CaseExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatchBodyClass {
    Empty,
    RaisesOnly,
    LogsOnly,
    RollbackOnly,
    Mixed,
    Silent,
}

/// Position-free module scope fed to [`classify_catches_in_body`] when any
/// `Исключение` block in the body calls a registered library module method.
pub struct CatchModuleContext<'a> {
    pub interface: Arc<ModuleInterface>,
    pub method: Option<&'a MethodDecl>,
    pub metadata: Option<Arc<ModuleMetadata>>,
}

pub fn classify_catch_body(body: &Body, except: &[StmtIdx]) -> CatchBodyClass {
    if except.is_empty() {
        return CatchBodyClass::Empty;
    }

    let mut flags = RecoveryFlags::default();
    let mut pending = Vec::new();
    scan_stmts(body, except, true, 0, &mut flags, &mut pending);
    resolve_pending_module_calls(body, std::slice::from_mut(&mut flags), &pending, || None);
    flags.into_class()
}

/// Classify all `Исключение` handlers of a single [`Body`] in one pass, building
/// common-module bindings and global-read shadow states at most once per body.
pub fn classify_catches_in_body<'a, F>(
    body: &Body,
    catches: &[(StmtId, &[StmtIdx])],
    module_ctx: F,
) -> Vec<(StmtId, CatchBodyClass)>
where
    F: FnOnce() -> Option<CatchModuleContext<'a>>,
{
    if catches.is_empty() {
        return Vec::new();
    }

    let mut flags: Vec<RecoveryFlags> = vec![RecoveryFlags::default(); catches.len()];
    let mut pending = Vec::new();
    for (idx, &(_, except)) in catches.iter().enumerate() {
        if !except.is_empty() {
            scan_stmts(body, except, true, idx, &mut flags[idx], &mut pending);
        }
    }
    resolve_pending_module_calls(body, &mut flags, &pending, module_ctx);

    catches
        .iter()
        .zip(flags)
        .map(|(&(id, except), catch_flags)| {
            let class =
                if except.is_empty() { CatchBodyClass::Empty } else { catch_flags.into_class() };
            (id, class)
        })
        .collect()
}

#[derive(Clone, Copy, Default)]
struct RecoveryFlags {
    raise: bool,
    log: bool,
    rollback: bool,
    other: bool,
}

impl RecoveryFlags {
    fn record(&mut self, kind: RecoveryKind) {
        match kind {
            RecoveryKind::Log => self.log = true,
            RecoveryKind::Rollback => self.rollback = true,
            RecoveryKind::None => self.other = true,
        }
    }

    fn into_class(self) -> CatchBodyClass {
        let RecoveryFlags {
            raise: has_raise,
            log: has_log,
            rollback: has_rollback,
            other: has_other,
        } = self;
        if let Some(pure) = match (has_raise, has_log, has_rollback, has_other) {
            (true, false, false, false) => Some(CatchBodyClass::RaisesOnly),
            (false, true, false, false) => Some(CatchBodyClass::LogsOnly),
            (false, false, true, false) => Some(CatchBodyClass::RollbackOnly),
            (false, false, false, true) => Some(CatchBodyClass::Silent),
            _ => None,
        } {
            return pure;
        }

        if has_raise || has_log {
            CatchBodyClass::Mixed
        } else if has_rollback {
            CatchBodyClass::RollbackOnly
        } else {
            CatchBodyClass::Silent
        }
    }
}

fn env_scope_from_modes(modes: CompilationModes) -> EnvScope {
    EnvScope { server_true: modes.desktop[1], server_false: modes.desktop[0], mobile: modes.mobile }
}

fn env_scope_from_preproc(modes: ModeEnvs) -> EnvScope {
    EnvScope {
        server_true: modes.possible[1],
        server_false: modes.possible[0],
        mobile: modes.possible_mobile,
    }
}

fn build_module_env_and_shadows(
    ctx: Option<CatchModuleContext<'_>>,
) -> (EnvScope, FxHashMap<NormName, EnvScope>) {
    let Some(ctx) = ctx else {
        return (EnvScope::all(), FxHashMap::default());
    };
    let metadata = ctx.metadata.as_deref();
    let method_env = match ctx.method {
        Some(decl) if decl.preproc_contradiction => EnvScope::empty(),
        Some(decl) => match metadata {
            Some(meta) => {
                env_scope_from_modes(decl.preproc_modes.method_modes(meta, &decl.directives).1)
            }
            None => env_scope_from_preproc(decl.preproc_modes),
        },
        None => match metadata {
            Some(meta) => env_scope_from_modes(ModeEnvs::ALL.variable_modes(meta, &[]).1),
            None => EnvScope::all(),
        },
    };

    let mut var_scopes: FxHashMap<NormName, EnvScope> = FxHashMap::default();
    for var in ctx.interface.variables() {
        if var.preproc_contradiction {
            continue;
        }
        let scope = match metadata {
            Some(meta) => {
                env_scope_from_modes(var.preproc_modes.variable_modes(meta, &var.directives).1)
            }
            None => env_scope_from_preproc(var.preproc_modes),
        };
        if scope.is_dead() {
            continue;
        }
        var_scopes
            .entry(NormName::intern(var.name.as_str()))
            .and_modify(|existing| *existing = existing.union(scope))
            .or_insert(scope);
    }

    let no_context = metadata
        .is_some_and(|m| m.module_type == bsl_metadata::ModuleType::FormModule)
        && ctx.method.is_some_and(|decl| {
            decl.directives.iter().any(|a| {
                matches!(
                    a,
                    AnnotationKind::AtServerNoContext | AnnotationKind::AtClientAtServerNoContext
                )
            })
        });
    let (module_member_scopes, form_member_scopes) =
        crate::call_graph::merge_implicit_member_shadows(&var_scopes, metadata);
    let member_scopes = match form_member_scopes {
        Some(form_scopes) if !no_context => form_scopes,
        _ => module_member_scopes.into_owned(),
    };
    (method_env, member_scopes)
}

/// Resolve each receiver expression that names a common module (directly, through a local
/// bound via `ОбщийМодуль`/`CommonModule`, or chained inline on that accessor), respecting
/// local, module-variable, form-member shadowing and preprocessor scope.
pub fn resolve_library_call_modules<'a, F>(
    body: &Body,
    receivers: &[ExprIdx],
    module_ctx: F,
) -> FxHashMap<ExprIdx, Name>
where
    F: FnOnce() -> Option<CatchModuleContext<'a>>,
{
    let mut resolved = FxHashMap::default();
    if receivers.is_empty() {
        return resolved;
    }

    let (method_env, member_scopes) = build_module_env_and_shadows(module_ctx());
    if method_env.is_dead() {
        return resolved;
    }

    let has_path_receiver =
        receivers.iter().any(|&receiver| matches!(body.expr_idx(receiver), Expr::Path(_)));
    let common_bindings =
        has_path_receiver.then(|| CommonModuleBindings::for_body(body, method_env, &member_scopes));

    let mut direct_paths: Vec<(ExprIdx, ExprId, &Name)> = Vec::new();
    let mut inline_accessors: Vec<(ExprIdx, ExprId, &Name, Name)> = Vec::new();

    for &receiver in receivers {
        let receiver_id = ExprId::from_idx(receiver);
        if body.is_await_expression(receiver) || body.is_torn_expression(receiver_id) {
            continue;
        }
        if let Expr::Path(module) = body.expr_idx(receiver) {
            if let Some(bound) = common_bindings.as_ref().and_then(|b| b.resolve(receiver)) {
                resolved.insert(receiver, bound.clone());
            } else {
                direct_paths.push((receiver, receiver_id, module));
            }
        } else if let Some((owner_expr, owner_name, target)) =
            common_module_call_owner_and_target(body, receiver)
        {
            inline_accessors.push((receiver, owner_expr, owner_name, target));
        }
    }

    if !direct_paths.is_empty() || !inline_accessors.is_empty() {
        let reads = direct_paths
            .iter()
            .map(|&(_, id, name)| (id, name))
            .chain(inline_accessors.iter().map(|&(_, id, name, _)| (id, name)));
        let states = classify_global_reads(body, method_env, &member_scopes, reads);
        for (receiver, receiver_id, module) in direct_paths {
            if states.get(&receiver_id) == Some(&GlobalReadState::LiveUnshadowed) {
                resolved.insert(receiver, module.clone());
            }
        }
        for (receiver, owner_expr, _, target) in inline_accessors {
            if states.get(&owner_expr) == Some(&GlobalReadState::LiveUnshadowed) {
                resolved.insert(receiver, target);
            }
        }
    }

    resolved
}

fn resolve_pending_module_calls<'a, F>(
    body: &Body,
    flags: &mut [RecoveryFlags],
    pending: &[(usize, ExprIdx, &str)],
    module_ctx: F,
) where
    F: FnOnce() -> Option<CatchModuleContext<'a>>,
{
    if pending.is_empty() {
        return;
    }

    let reg = registry();
    let receivers: Vec<ExprIdx> = pending.iter().map(|&(_, receiver, _)| receiver).collect();
    let resolved = resolve_library_call_modules(body, &receivers, module_ctx);

    for &(catch_idx, receiver, method) in pending {
        let library = resolved
            .get(&receiver)
            .and_then(|module| reg.lookup_module_method(module.as_str(), method));
        flags[catch_idx]
            .record(classify_entry_or_name(library.or_else(|| reg.lookup_global(method)), method));
    }
}

/// Walk statements across control-flow branches in source order.
/// `raise_escapes` flips to `false` inside a nested `Попытка` body (where a `Raise` is caught
/// locally); `visit_nested_except` controls whether the `Исключение` part of a nested `Попытка`
/// is traversed.
fn walk_branch_stmts(
    body: &Body,
    stmts: &[StmtIdx],
    raise_escapes: bool,
    visit_nested_except: bool,
    visit_leaf: &mut impl FnMut(StmtIdx, bool),
) {
    for &stmt_idx in stmts {
        match body.stmt_idx(stmt_idx) {
            Stmt::If(if_stmt) => {
                walk_branch_stmts(
                    body,
                    &if_stmt.then_branch,
                    raise_escapes,
                    visit_nested_except,
                    visit_leaf,
                );
                for (_, branch) in if_stmt.elsif_branches.iter() {
                    walk_branch_stmts(body, branch, raise_escapes, visit_nested_except, visit_leaf);
                }
                if let Some(branch) = &if_stmt.else_branch {
                    walk_branch_stmts(body, branch, raise_escapes, visit_nested_except, visit_leaf);
                }
            }
            Stmt::PreprocIf(preproc) => {
                walk_branch_stmts(
                    body,
                    &preproc.then_branch,
                    raise_escapes,
                    visit_nested_except,
                    visit_leaf,
                );
                for (_, _, branch) in preproc.elsif_branches.iter() {
                    walk_branch_stmts(body, branch, raise_escapes, visit_nested_except, visit_leaf);
                }
                if let Some(branch) = &preproc.else_branch {
                    walk_branch_stmts(body, branch, raise_escapes, visit_nested_except, visit_leaf);
                }
            }
            Stmt::While { body: loop_body, .. }
            | Stmt::For { body: loop_body, .. }
            | Stmt::ForEach { body: loop_body, .. } => {
                walk_branch_stmts(body, loop_body, raise_escapes, visit_nested_except, visit_leaf);
            }
            Stmt::Try { body: try_body, except } => {
                walk_branch_stmts(body, try_body, false, visit_nested_except, visit_leaf);
                if visit_nested_except {
                    walk_branch_stmts(body, except, raise_escapes, visit_nested_except, visit_leaf);
                }
            }
            _ => visit_leaf(stmt_idx, raise_escapes),
        }
    }
}

/// Collects recovery actions on every control-flow path of the handler:
/// a `Raise` (or log/rollback call) inside an `Если`/loop branch is a real
/// conditional rethrow, so the branching statements themselves are
/// transparent. `raise_escapes` is false inside a nested `Попытка` body —
/// a `Raise` there is caught by the nested handler and never leaves the
/// outer one; only the nested handler's own statements rethrow outward.
fn scan_stmts<'a>(
    body: &'a Body,
    stmts: &[StmtIdx],
    raise_escapes: bool,
    catch_idx: usize,
    flags: &mut RecoveryFlags,
    pending: &mut Vec<(usize, ExprIdx, &'a str)>,
) {
    walk_branch_stmts(body, stmts, raise_escapes, true, &mut |stmt_idx, escapes| match body
        .stmt_idx(stmt_idx)
    {
        Stmt::Raise { .. } => {
            if escapes {
                flags.raise = true;
            } else {
                flags.other = true;
            }
        }
        Stmt::Expr(expr_id) => {
            if let Some(kind) = recovery_kind_or_defer(body, *expr_id, catch_idx, pending) {
                flags.record(kind);
            }
        }
        _ => flags.other = true,
    });
}

/// The calls that are statements of their own among `stmts`, in source order across all branches.
/// Returns `(stmt_idx, call_expr)`. With `nested_handlers` off, the `Исключение` part of a
/// `Попытка` is left out.
pub fn statement_calls(
    body: &Body,
    stmts: &[StmtIdx],
    nested_handlers: bool,
) -> Vec<(StmtIdx, ExprId)> {
    let mut calls = Vec::new();
    walk_branch_stmts(body, stmts, true, nested_handlers, &mut |stmt_idx, _| {
        if let Stmt::Expr(call) = body.stmt_idx(stmt_idx) {
            if matches!(body.expr_idx(*call), Expr::Call { .. } | Expr::MethodCall { .. }) {
                calls.push((stmt_idx, ExprId::from_idx(*call)));
            }
        }
    });
    calls
}

/// Extract `(optional receiver expression, method name)` from a bare or qualified call expression.
pub fn call_receiver_and_method(body: &Body, expr_id: ExprIdx) -> Option<(Option<ExprIdx>, &Name)> {
    match body.expr_idx(expr_id) {
        Expr::Call { callee, .. } => match body.expr_idx(*callee) {
            Expr::Path(name) => Some((None, name)),
            Expr::Field { base, field } => Some((Some(*base), field)),
            _ => None,
        },
        Expr::MethodCall { receiver, method, .. } => Some((Some(*receiver), method)),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveryKind {
    Log,
    Rollback,
    None,
}

fn classify_entry_or_name(
    entry: Option<&bsl_platform::security::SecurityEntry>,
    name: &str,
) -> RecoveryKind {
    if let Some(entry) = entry {
        match entry.category {
            Category::Logging => return RecoveryKind::Log,
            Category::Transaction => return RecoveryKind::Rollback,
            _ => {}
        }
    }
    if name_is_error_report_sink(name) {
        RecoveryKind::Log
    } else {
        RecoveryKind::None
    }
}

fn recovery_kind_or_defer<'a>(
    body: &'a Body,
    expr_id: ExprIdx,
    catch_idx: usize,
    pending: &mut Vec<(usize, ExprIdx, &'a str)>,
) -> Option<RecoveryKind> {
    let reg = registry();
    // A library method counts only under a module that exports it (directly, via a local
    // bound through `ОбщийМодуль`/`CommonModule`, or chained directly on that accessor).
    // A platform name is accepted after a dot as well: `Сообщить` is also what sends a
    // `СообщениеПользователю`, and an external connection offers the global context of the
    // other infobase.
    let mut qualified = |receiver: ExprIdx, method: &'a str| {
        if reg.has_module_method(method) {
            pending.push((catch_idx, receiver, method));
            None
        } else {
            Some(classify_entry_or_name(reg.lookup_global(method), method))
        }
    };
    match call_receiver_and_method(body, expr_id) {
        Some((None, name)) => {
            Some(classify_entry_or_name(reg.lookup_global(name.as_str()), name.as_str()))
        }
        Some((Some(receiver), method)) => qualified(receiver, method.as_str()),
        None => Some(RecoveryKind::None),
    }
}

/// Recognizes user/BSP error-reporting helpers by name: a recording or
/// notifying verb combined with an error/log/problem/warning/event noun
/// (`ЗаписатьОшибкуВЖурналРегистрации`, `ДобавитьСообщениеДляЖурналаРегистрации`,
/// `СообщитьОПроблеме`, `ПоказатьПредупреждение`, `ЗаписатьСобытие…`,
/// `WriteErrorToLog`, `AddMessageForEventLog`, `LogError`, …).
///
/// The platform security registry only knows global logging primitives, but the
/// bulk of BSP/application handlers report through such named helpers. Pure
/// formatters and getters (`ПодробноеПредставлениеОшибки`, `ОписаниеОшибки`,
/// `ИнформацияОбОшибке`) carry the noun but no recording verb, so they are not
/// treated as logging and a handler that only formats the error stays `Silent`.
fn name_is_error_report_sink(name: &str) -> bool {
    russian_name_is_error_report_sink(name) || english_name_is_error_report_sink(name)
}

fn russian_name_is_error_report_sink(name: &str) -> bool {
    const VERBS: &[&str] = &[
        "запис",     // Записать… / Запись…
        "добав",     // ДобавитьОшибку / ДобавитьСообщение…
        "зафиксир",  // ЗафиксироватьОшибку
        "зарегистр", // ЗарегистрироватьОшибку
        "регистрац", // РегистрацияОшибки
        "вывест",    // ВывестиОшибку
        "показа",    // ПоказатьОшибку / ПоказатьПредупреждение
        "сообщи",    // СообщитьОбОшибке / СообщитьОПроблеме (но не `Сообщение…`)
        "оповест",   // Оповестить…
        "сохран",    // СохранитьОшибкуВЖурнал
    ];
    const NOUNS: &[&str] = &[
        "ошибк",      // ЗаписатьОшибку…
        "журнал",     // …ВЖурналРегистрации
        "проблем",    // СообщитьОПроблеме
        "предупрежд", // ПоказатьПредупреждение
        "событи",     // ЗаписатьСобытиеЖурнала / ДобавитьСобытие…
    ];

    let lower = name.fold_lower();
    VERBS.iter().any(|verb| lower.contains(verb)) && NOUNS.iter().any(|noun| lower.contains(noun))
}

/// English counterpart of the Russian table. English stems are short and sit
/// inside unrelated words (`log` in `Catalog`/`Dialog`, `add` in `Address`),
/// so each name is split into words (CamelCase, `_`, digits) and a stem must
/// equal a whole word; a verb and a noun must be two different words. `log`
/// is a verb only as the leading word (`LogError`): elsewhere it is the noun
/// (`ReadEventLog`, `EventLogLevel`).
fn english_name_is_error_report_sink(name: &str) -> bool {
    const VERBS: &[&str] =
        &["write", "add", "record", "register", "report", "notify", "show", "save"];
    // `EventLog` needs no entry of its own: it splits into `event` + `log`.
    const NOUNS: &[&str] = &["error", "log", "event", "problem", "warning"];

    let words = name_words(name);
    // `RegisterEventHandler` / `AddErrorHandler` wire a handler up; they do not report.
    if words.iter().any(|word| word == "handler" || word == "handlers") {
        return false;
    }
    let is_noun = |word: &str| {
        NOUNS.contains(&word) || word.strip_suffix('s').is_some_and(|stem| NOUNS.contains(&stem))
    };
    words.iter().enumerate().any(|(verb_at, verb)| {
        (VERBS.contains(&verb.as_str()) || (verb_at == 0 && verb == "log"))
            && words.iter().enumerate().any(|(noun_at, noun)| noun_at != verb_at && is_noun(noun))
    })
}

/// Lower-cased words of an identifier: splits at non-letters (`_`, digits),
/// at a lower→upper step (`WriteLog` → `write`, `log`) and at the end of an
/// acronym (`HTTPError` → `http`, `error`). An all-caps run without separators
/// stays one word: it carries no boundaries to split at.
fn name_words(name: &str) -> Vec<String> {
    let chars: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (at, &ch) in chars.iter().enumerate() {
        if !ch.is_alphabetic() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current).fold_lower());
            }
            continue;
        }
        let prev = at.checked_sub(1).map(|i| chars[i]);
        let next = chars.get(at + 1).copied();
        let starts_word = ch.is_uppercase()
            && prev.is_some_and(|p| {
                p.is_lowercase() || (p.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if starts_word && !current.is_empty() {
            words.push(std::mem::take(&mut current).fold_lower());
        }
        current.push(ch);
    }
    if !current.is_empty() {
        words.push(current.fold_lower());
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::body::lower_method;
    use syntax::SyntaxKind;

    fn parse_lower(code: &str) -> Body {
        let parse = parser::parse(code);
        let root = parse.syntax_node();
        let method_node = root
            .descendants()
            .find(|n| matches!(n.kind(), SyntaxKind::FUNCTION_DEF | SyntaxKind::PROCEDURE_DEF))
            .expect("Should have a method");
        let is_function = method_node.kind() == SyntaxKind::FUNCTION_DEF;
        std::sync::Arc::unwrap_or_clone(lower_method(&method_node, is_function).body)
    }

    fn first_try_except(body: &Body) -> &[StmtIdx] {
        for &stmt_idx in body.body_stmts.iter() {
            if let Stmt::Try { except, .. } = body.stmt_idx(stmt_idx) {
                return except;
            }
        }
        &[]
    }

    #[test]
    fn empty_except_is_empty() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Empty);
    }

    #[test]
    fn raise_only_is_raises_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::RaisesOnly);
    }

    #[test]
    fn message_call_is_logs_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Сообщить("error");
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::LogsOnly);
    }

    #[test]
    fn raise_plus_log_is_mixed() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Сообщить("error");
        ВызватьИсключение;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn silent_swallow_is_silent() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Х = 1;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn rollback_only_is_rollback_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::RollbackOnly);
    }

    #[test]
    fn rollback_plus_log_is_mixed() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
        Сообщить("error");
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn qualified_logging_call_is_logs_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОбщегоНазначения.СообщитьПользователю("error");
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::LogsOnly);
    }

    /// The method belongs to the library modules that export it. The same name on another object,
    /// or a procedure of the module itself called bare, promises no message to anybody.
    #[test]
    fn a_library_message_counts_only_under_its_module() {
        for (call, class) in [
            ("ОбщегоНазначения.СообщитьПользователю(\"сбой\")", CatchBodyClass::LogsOnly),
            ("ОбщегоНазначенияКлиент.СообщитьПользователю(\"сбой\")", CatchBodyClass::LogsOnly),
            (
                "общегоназначенияклиентсервер.сообщитьпользователю(\"сбой\")",
                CatchBodyClass::LogsOnly,
            ),
            ("Common.MessageToUser(\"сбой\")", CatchBodyClass::LogsOnly),
            ("CommonUseClient.MessageToUser(\"сбой\")", CatchBodyClass::LogsOnly),
            ("ОбщегоНазначения.MessageToUser(\"сбой\")", CatchBodyClass::Silent),
            ("Common.СообщитьПользователю(\"сбой\")", CatchBodyClass::Silent),
            ("Корзина.СообщитьПользователю(\"сбой\")", CatchBodyClass::Silent),
            ("Контекст.ОбщегоНазначения.СообщитьПользователю(\"сбой\")", CatchBodyClass::Silent),
            ("СообщитьПользователю(\"сбой\")", CatchBodyClass::Silent),
            // Platform names keep counting after a dot.
            ("Сообщение.Сообщить()", CatchBodyClass::LogsOnly),
            ("Соединение.ОтменитьТранзакцию()", CatchBodyClass::RollbackOnly),
        ] {
            let body = parse_lower(&format!(
                "Процедура Тест()\nПопытка\nДействие();\nИсключение\n{call};\nКонецПопытки;\nКонецПроцедуры\n"
            ));
            assert_eq!(classify_catch_body(&body, first_try_except(&body)), class, "{call}");
        }
    }

    #[test]
    fn library_message_resolves_bound_and_inline_common_module_receivers() {
        let bound_ru = parse_lower(
            r#"
Процедура Тест()
    М = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
    Попытка
        А = 1 / 0;
    Исключение
        М.СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        assert_eq!(
            classify_catch_body(&bound_ru, first_try_except(&bound_ru)),
            CatchBodyClass::LogsOnly
        );

        let bound_en = parse_lower(
            r#"
Procedure Test()
    Mod = CommonUseClient.CommonModule("CommonUseClient");
    Try
        A = 1 / 0;
    Except
        Mod.MessageToUser(ErrorDescription());
    EndTry;
EndProcedure
"#,
        );
        assert_eq!(
            classify_catch_body(&bound_en, first_try_except(&bound_en)),
            CatchBodyClass::LogsOnly
        );

        let inline_accessor = parse_lower(
            r#"
Процедура Тест()
    Попытка
        А = 1 / 0;
    Исключение
        ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначенияКлиент").СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        assert_eq!(
            classify_catch_body(&inline_accessor, first_try_except(&inline_accessor)),
            CatchBodyClass::LogsOnly
        );

        let bound_other = parse_lower(
            r#"
Процедура Тест()
    М = ОбщегоНазначения.ОбщийМодуль("Корзина");
    Попытка
        А = 1 / 0;
    Исключение
        М.СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        assert_eq!(
            classify_catch_body(&bound_other, first_try_except(&bound_other)),
            CatchBodyClass::Silent
        );

        let shadowed_owner = parse_lower(
            r#"
Процедура Тест(ОбщегоНазначения)
    Попытка
        А = 1 / 0;
    Исключение
        ОбщегоНазначения.СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        assert_eq!(
            classify_catch_body(&shadowed_owner, first_try_except(&shadowed_owner)),
            CatchBodyClass::Silent
        );

        let clobbered_in_try = parse_lower(
            r#"
Процедура Тест()
    М = ОбщегоНазначения.ОбщийМодуль("ОбщегоНазначения");
    Попытка
        М = Новый Структура;
        Действие();
    Исключение
        М.СообщитьПользователю(ОписаниеОшибки());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        assert_eq!(
            classify_catch_body(&clobbered_in_try, first_try_except(&clobbered_in_try)),
            CatchBodyClass::Silent
        );
    }

    #[test]
    fn conditional_raise_in_if_is_raises_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Если ИнформацияОбОшибке().Описание <> ТекстИсключенияДублирование Тогда
            ВызватьИсключение;
        КонецЕсли;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::RaisesOnly);
    }

    #[test]
    fn raise_in_else_branch_counts() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Если ИзвестнаяОшибка Тогда
            Лог = 1;
        Иначе
            ВызватьИсключение;
        КонецЕсли;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn conditional_log_is_logs_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Если НужноЛогировать Тогда
            Сообщить("error");
        КонецЕсли;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::LogsOnly);
    }

    #[test]
    fn raise_in_loop_counts() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Для Каждого Ошибка Из Ошибки Цикл
            ВызватьИсключение;
        КонецЦикла;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::RaisesOnly);
    }

    #[test]
    fn conditional_swallow_is_still_silent() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Если Условие Тогда
            Х = 1;
        КонецЕсли;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn raise_inside_nested_try_body_does_not_count() {
        // The nested handler catches it before it can leave the outer one.
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Попытка
            ВызватьИсключение;
        Исключение
        КонецПопытки;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn raise_inside_nested_try_handler_counts() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        Попытка
            ЗаписатьОшибку();
        Исключение
            ВызватьИсключение;
        КонецПопытки;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn unknown_call_is_silent() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОбработатьОшибку();
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn named_log_helper_is_logs_only() {
        for callee in [
            "ЗаписатьОшибкуВЖурналРегистрации",
            "ДобавитьСообщениеДляЖурналаРегистрации",
            "СообщитьОПроблеме",
            "ПоказатьПредупреждение",
            "ОбработкаОшибок.ЗаписатьОшибку",
        ] {
            let code = format!(
                r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        {callee}(ИнформацияОбОшибке());
    КонецПопытки;
КонецПроцедуры
"#
            );
            let body = parse_lower(&code);
            let except = first_try_except(&body);
            assert_eq!(
                classify_catch_body(&body, except),
                CatchBodyClass::LogsOnly,
                "callee `{callee}` should be recognized as logging"
            );
        }
    }

    fn class_of_except_call(try_kw: (&str, &str, &str), call: &str) -> CatchBodyClass {
        let (try_, except_, end_try) = try_kw;
        let code = format!(
            "Procedure Test(E, T)\n    {try_}\n        A = 1 / 0;\n    {except_}\n        {call};\n    {end_try};\nEndProcedure\n"
        );
        let body = parse_lower(&code);
        classify_catch_body(&body, first_try_except(&body))
    }

    const ENGLISH_KEYWORDS: (&str, &str, &str) = ("Try", "Except", "EndTry");
    const RUSSIAN_KEYWORDS: (&str, &str, &str) = ("Попытка", "Исключение", "КонецПопытки");

    #[test]
    fn issue_table_calls_are_logs_only_in_both_keyword_languages() {
        for keywords in [ENGLISH_KEYWORDS, RUSSIAN_KEYWORDS] {
            for call in [
                "WriteErrorToLog(E, T)",
                "WriteErrorToEventLog(E, T)",
                "LogError(E, T)",
                "EventLogClient.AddMessageForEventLog(E, \"Error\", T)",
                "WriteLogEvent(\"E\", EventLogLevel.Error, , , T)",
                "ЗаписатьОшибкуВЖурнал(E, T)",
                "ЖурналРегистрацииКлиент.ДобавитьСообщениеДляЖурналаРегистрации(E, \"Ошибка\", T)",
            ] {
                assert_eq!(
                    class_of_except_call(keywords, call),
                    CatchBodyClass::LogsOnly,
                    "`{call}` should be recognized as logging"
                );
            }
        }
    }

    #[test]
    fn english_log_helper_names_are_logs_only() {
        for call in [
            "ErrorHandler.LogError(E)",
            "RecordError(E)",
            "RegisterProblem(E)",
            "ReportError(E)",
            "NotifyAboutError(E)",
            "ShowWarning(E)",
            "SaveErrorToLog(E)",
            "write_error_to_log(E)",
            "WRITE_ERROR_TO_LOG(E)",
            "LogEvent(E)",
            "Logger.LogWarning(E)",
            "AddEventLogRecord(E)",
            "Write2Error(E)",
            "WriteLog2(E)",
        ] {
            assert_eq!(
                class_of_except_call(ENGLISH_KEYWORDS, call),
                CatchBodyClass::LogsOnly,
                "`{call}` should be recognized as logging"
            );
        }
    }

    #[test]
    fn log_inside_a_word_is_not_logging() {
        for call in
            ["AddToCatalog(E)", "ShowDialog(E)", "WriteDialog(E)", "SaveBlog(E)", "ShowAnalog(E)"]
        {
            assert_eq!(
                class_of_except_call(ENGLISH_KEYWORDS, call),
                CatchBodyClass::Silent,
                "`{call}` must not be recognized as logging"
            );
        }
    }

    #[test]
    fn english_verb_or_noun_alone_is_not_logging() {
        for call in [
            "Write(E)",
            "WriteFile(E)",
            "AddItem(E)",
            "ShowForm(E)",
            "GetErrorText(E)",
            "FormatError(E)",
            "ErrorDescription(E)",
            "LogLevel(E)",
            "AddressError(E)",
            "RegisterEventHandler(E)",
            "AddErrorHandler(E)",
            "ReadEventLog(E)",
            "GetEventLogLevel(E)",
            "CatalogError(E)",
        ] {
            assert_eq!(
                class_of_except_call(ENGLISH_KEYWORDS, call),
                CatchBodyClass::Silent,
                "`{call}` must not be recognized as logging"
            );
        }
    }

    #[test]
    fn error_formatter_only_stays_silent() {
        // A getter/formatter carries the error noun but no recording verb: the
        // handler still does nothing with the formatted error.
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ПодробноеПредставлениеОшибки(ИнформацияОбОшибке());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn error_message_constructor_statement_stays_silent() {
        // `Сообщение…` is a noun (constructor/getter), not the `Сообщить` verb:
        // a bare constructor statement still does nothing with the error.
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        СообщениеОбОшибке(ИнформацияОбОшибке());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn error_accumulator_helper_is_logs_only() {
        // The `СписокОшибок`/`ДобавитьОшибкуПользователю` pattern is the standard
        // BSP way to surface collected errors, so it counts as reporting.
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ДобавитьОшибкуПользователю(СписокОшибок, "Поле", ОписаниеОшибки(), Неопределено);
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::LogsOnly);
    }

    #[test]
    fn rollback_plus_named_log_is_mixed() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОтменитьТранзакцию();
        ЗаписатьОшибкуВЖурналРегистрации(ИнформацияОбОшибке());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn local_event_wrapper_with_return_is_mixed() {
        // A module-local wrapper around the journal write: `Записать… Событие…`.
        // The call plus `Возврат` is a log and an other statement, so Mixed.
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ЗаписатьСобытиеПодсистемы("Не разобрано: " + ПодробноеПредставлениеОшибки(ИнформацияОбОшибке()), УровеньЖурналаРегистрации.Ошибка);
        Возврат;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Mixed);
    }

    #[test]
    fn local_event_wrapper_alone_is_logs_only() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ЗафиксироватьСобытие(ИнформацияОбОшибке());
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::LogsOnly);
    }

    #[test]
    fn unnamed_call_with_return_stays_silent() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ОбработатьДанные(ИнформацияОбОшибке());
        Возврат;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }

    #[test]
    fn verb_with_foreign_noun_stays_silent() {
        let body = parse_lower(
            r#"
Процедура Тест()
    Попытка
        Действие();
    Исключение
        ЗаписатьФайл(ИнформацияОбОшибке());
        Возврат;
    КонецПопытки;
КонецПроцедуры
"#,
        );
        let except = first_try_except(&body);
        assert_eq!(classify_catch_body(&body, except), CatchBodyClass::Silent);
    }
}
