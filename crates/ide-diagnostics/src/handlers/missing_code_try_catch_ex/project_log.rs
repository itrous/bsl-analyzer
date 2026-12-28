//! Whether a handler reports its error through a procedure of the project.

use crate::BodyContext;
use hir::catch_class::statement_calls;
use hir::{
    Body, CandidateId, DefWithBodyId, Expr, ExprId, IdConversion, InferOwnerResult, MethodId, Name,
    Stmt, StmtId,
};
use rustc_hash::FxHashMap;
use stdx::case::eq_ignore_case;

/// How many procedures one handler may lead through before the search gives up. Reached, it
/// leaves the effect unproven, and the diagnostic stays.
const MAX_FOLLOWED: usize = 64;

pub(super) enum ProjectLog {
    /// A called procedure writes to the event log.
    Written,
    /// Nothing is known about the named procedure: neither the platform nor the project has it.
    Unknown(String),
    Absent,
}

/// Reads the procedures the handler of `try_stmt` calls, and those they call.
pub(super) fn project_log(ctx: &BodyContext, try_stmt: StmtId) -> ProjectLog {
    let body = ctx.body();
    let Stmt::Try { except, .. } = body.stmt(try_stmt) else { return ProjectLog::Absent };
    let calls = statement_calls(body, except, true);
    if calls.is_empty() {
        return ProjectLog::Absent;
    }
    let inference = ctx.infer();
    let mut followed = FxHashMap::default();
    if calls.iter().any(|&call| {
        let targets = targets(&inference, body, call);
        !targets.is_empty() && targets.iter().all(|&method| writes_log(ctx, method, &mut followed))
    }) {
        return ProjectLog::Written;
    }
    calls
        .into_iter()
        .filter(|&call| targets(&inference, body, call).is_empty())
        .find_map(|call| unknown_name(ctx, body, call))
        .map_or(ProjectLog::Absent, ProjectLog::Unknown)
}

/// Whether `method` writes to the event log on some path of its own: what a handler inside it
/// writes tells of another error.
fn writes_log(
    ctx: &BodyContext,
    method: MethodId,
    followed: &mut FxHashMap<MethodId, bool>,
) -> bool {
    if let Some(&known) = followed.get(&method) {
        return known;
    }
    if followed.len() == MAX_FOLLOWED {
        return false;
    }
    // A recursive call finds this and adds nothing to the proof.
    followed.insert(method, false);
    let writes = body_writes_log(ctx, method, followed);
    followed.insert(method, writes);
    writes
}

fn body_writes_log(
    ctx: &BodyContext,
    method: MethodId,
    followed: &mut FxHashMap<MethodId, bool>,
) -> bool {
    ctx.check_cancellation();
    let bodies = ctx.provider().module_bodies(method.module);
    let Some(body) = bodies.body(method.local_id) else { return false };
    let calls = statement_calls(body, body.body_stmts_typed(), false);
    if calls.is_empty() {
        return false;
    }
    let owner = DefWithBodyId::Method(method.local_id);
    let inference = ctx.provider().infer_owner(method.module.file_id, owner);
    calls.into_iter().any(|call| {
        let targets = targets(&inference, body, call);
        is_log_write(body, call, targets.is_empty())
            || (!targets.is_empty()
                && targets.iter().all(|&method| writes_log(ctx, method, followed)))
    })
}

/// The project methods inference offers for the call. Empty for a platform or unresolved one.
fn targets(inference: &InferOwnerResult, body: &Body, call: ExprId) -> Vec<MethodId> {
    let callee = match body.expr(call) {
        Expr::Call { callee, .. } => Some(ExprId::from_idx(*callee)),
        _ => None,
    };
    inference
        .call_arg_bindings()
        .iter()
        .filter(|binding| binding.call_expr == call || Some(binding.call_expr) == callee)
        .flat_map(|binding| binding.candidate.candidates.as_slice())
        .filter_map(|signature| match signature.id {
            CandidateId::User { method, .. } => Some(MethodId::from(method)),
            _ => None,
        })
        .collect()
}

/// The platform function, or the library method that client code logs through.
fn is_log_write(body: &Body, call: ExprId, not_a_project_method: bool) -> bool {
    match callee_name(body, call) {
        Some((None, method)) => {
            not_a_project_method
                && is_one_of(method, &["ЗаписьЖурналаРегистрации", "WriteLogEvent"])
        }
        Some((Some(module), method)) => {
            is_one_of(
                module,
                &["ЖурналРегистрации", "ЖурналРегистрацииКлиент", "EventLog", "EventLogClient"],
            ) && is_one_of(
                method,
                &["ДобавитьСообщениеДляЖурналаРегистрации", "AddMessageForEventLog"],
            )
        }
        None => false,
    }
}

fn is_one_of(name: &Name, names: &[&str]) -> bool {
    names.iter().any(|known| eq_ignore_case(name.as_str(), known))
}

/// `Имя(…)` or `Модуль.Имя(…)`.
fn callee_name(body: &Body, call: ExprId) -> Option<(Option<&Name>, &Name)> {
    let (receiver, method) = match body.expr(call) {
        Expr::Call { callee, .. } => match body.expr(ExprId::from_idx(*callee)) {
            Expr::Path(name) => return Some((None, name)),
            Expr::Field { base, field } => (*base, field),
            _ => return None,
        },
        Expr::MethodCall { receiver, method, .. } => (*receiver, method),
        _ => return None,
    };
    match body.expr(ExprId::from_idx(receiver)) {
        Expr::Path(module) => Some((Some(module), method)),
        _ => None,
    }
}

/// The name of a call that should lead to a project procedure and does not. A method of a value
/// is not one: the value is no module whose text could be read.
fn unknown_name(ctx: &BodyContext, body: &Body, call: ExprId) -> Option<String> {
    match callee_name(body, call)? {
        (None, method) => {
            let platform = bsl_platform::PlatformGlobalCatalog::instance();
            platform.lookup(method.as_str()).is_none().then(|| method.to_string())
        }
        (Some(module), method) => ctx
            .resolve_common_module(module.as_str())
            .is_some()
            .then(|| format!("{module}.{method}")),
    }
}
