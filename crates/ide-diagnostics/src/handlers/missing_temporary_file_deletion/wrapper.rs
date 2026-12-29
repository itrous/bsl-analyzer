//! Deletion of a temporary file through a procedure of the project.

use super::{collect_referenced_vars, extract_call_path};
use crate::BodyContext;
use hir::{
    Body, CandidateId, DefWithBodyId, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult,
    MethodId, Stmt, StmtIdx,
};
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::CaseExt;

/// How many procedures one body may lead through before the search gives up. Reached, it leaves
/// the deletion unproven, and the diagnostic stays.
const MAX_FOLLOWED: usize = 64;

/// The variables of `known_vars` that a call hands to a project procedure deleting the file.
pub(super) fn deleted_by_wrappers(
    ctx: &BodyContext,
    deletion_methods: &Regex,
    known_vars: &FxHashSet<String>,
) -> FxHashMap<ExprIdx, FxHashSet<String>> {
    let body = ctx.body();
    let mut deleted: FxHashMap<ExprIdx, FxHashSet<String>> = FxHashMap::default();
    let mut search = Search { ctx, deletion_methods, followed: FxHashMap::default() };
    for (call, expr) in body.exprs_iter() {
        for (position, &arg) in call_args(expr).iter().enumerate() {
            let Expr::Path(name) = body.expr_idx(arg) else { continue };
            let name = name.as_str().fold_lower();
            if !known_vars.contains(&name) {
                continue;
            }
            let inference = ctx.infer();
            if search.call_deletes(&inference, body, call, position) {
                deleted.entry(call.to_idx()).or_default().insert(name);
            }
        }
    }
    deleted
}

struct Search<'a, 'c> {
    ctx: &'a BodyContext<'c>,
    deletion_methods: &'a Regex,
    /// Whether a method deletes the file named by its parameter at the position.
    followed: FxHashMap<(MethodId, usize), bool>,
}

impl Search<'_, '_> {
    /// Every method the call may reach deletes the file passed at `position`.
    fn call_deletes(
        &mut self,
        inference: &InferOwnerResult,
        body: &Body,
        call: ExprId,
        position: usize,
    ) -> bool {
        let targets = targets(inference, body, call);
        !targets.is_empty() && targets.into_iter().all(|method| self.deletes(method, position))
    }

    fn deletes(&mut self, method: MethodId, position: usize) -> bool {
        if let Some(&known) = self.followed.get(&(method, position)) {
            return known;
        }
        if self.followed.len() == MAX_FOLLOWED {
            return false;
        }
        // A recursive call finds this and adds nothing to the proof.
        self.followed.insert((method, position), false);
        let deletes = self.body_deletes(method, position);
        self.followed.insert((method, position), deletes);
        deletes
    }

    /// The last statement that names the parameter decides: a procedure may clear the path first
    /// and write the file after that. A conditional deletion is enough, because a wrapper usually
    /// checks that the file exists; one that only a handler makes is not, it runs after a failure.
    fn body_deletes(&mut self, method: MethodId, position: usize) -> bool {
        let provider = self.ctx.provider();
        provider.check_cancellation();
        let bodies = provider.module_bodies(method.module);
        let Some(body) = bodies.body(method.local_id) else { return false };
        let Some(param) = body.params().nth(position) else { return false };
        let param = body.binding(param).name.as_str().fold_lower();
        if is_reassigned(body, &param) {
            return false;
        }

        let owner = DefWithBodyId::Method(method.local_id);
        let inference = provider.infer_owner(method.module.file_id, owner);
        let params = FxHashSet::from_iter([param]);
        let mut values = Vec::new();
        collect_values(body, body.body_stmts_typed(), &mut values);
        let mut deleted = false;
        for value in values {
            if mentions(body, value, &params) {
                deleted = self.value_deletes(&inference, body, value, &params);
            }
        }
        deleted
    }

    fn value_deletes(
        &mut self,
        inference: &InferOwnerResult,
        body: &Body,
        value: ExprIdx,
        params: &FxHashSet<String>,
    ) -> bool {
        let args = call_args(body.expr_idx(value));
        let path = called_path(body, value);
        if self.deletion_methods.is_match(&path) {
            // The second argument of a move names the file that the move creates.
            let gone = if is_move(&path) { &args[..args.len().min(1)] } else { args };
            return gone.iter().any(|&arg| mentions(body, arg, params));
        }
        args.iter().enumerate().any(|(position, &arg)| {
            is_var(body, arg, params)
                && self.call_deletes(inference, body, ExprId::from_idx(value), position)
        })
    }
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

fn call_args(expr: &Expr) -> &[ExprIdx] {
    match expr {
        Expr::Call { args, .. } | Expr::MethodCall { args, .. } => args,
        _ => &[],
    }
}

fn called_path(body: &Body, call: ExprIdx) -> String {
    match body.expr_idx(call) {
        Expr::Call { callee, .. } => extract_call_path(body, *callee),
        Expr::MethodCall { method, .. } => method.as_str().to_string(),
        _ => String::new(),
    }
}

fn is_move(path: &str) -> bool {
    let name = path.rsplit('.').next().unwrap_or(path).fold_lower();
    name == "переместитьфайл" || name == "movefile"
}

fn mentions(body: &Body, expr: ExprIdx, vars: &FxHashSet<String>) -> bool {
    let mut named = FxHashSet::default();
    collect_referenced_vars(body, expr, vars, &mut named);
    !named.is_empty()
}

fn is_var(body: &Body, expr: ExprIdx, vars: &FxHashSet<String>) -> bool {
    matches!(body.expr_idx(expr), Expr::Path(name) if vars.contains(&name.as_str().fold_lower()))
}

/// Another value in the parameter: what is deleted later may be another file.
fn is_reassigned(body: &Body, param: &str) -> bool {
    body.stmts_iter().any(|(_, stmt)| {
        matches!(stmt, Stmt::Assign { target, .. }
            if matches!(body.expr_idx(*target), Expr::Path(name)
                if name.as_str().fold_lower() == param))
    })
}

/// The values that statements compute, in source order, outside every `Исключение`.
fn collect_values(body: &Body, stmts: &[StmtIdx], values: &mut Vec<ExprIdx>) {
    for &stmt in stmts {
        match body.stmt_idx(stmt) {
            Stmt::Expr(value)
            | Stmt::Assign { value, .. }
            | Stmt::Return { value: Some(value) } => {
                values.push(match body.expr_idx(*value) {
                    Expr::Await { expr } => *expr,
                    _ => *value,
                });
            }
            Stmt::If(branches) => {
                collect_values(body, &branches.then_branch, values);
                for (_, branch) in branches.elsif_branches.iter() {
                    collect_values(body, branch, values);
                }
                if let Some(branch) = &branches.else_branch {
                    collect_values(body, branch, values);
                }
            }
            Stmt::PreprocIf(branches) => {
                collect_values(body, &branches.then_branch, values);
                for (_, _, branch) in branches.elsif_branches.iter() {
                    collect_values(body, branch, values);
                }
                if let Some(branch) = &branches.else_branch {
                    collect_values(body, branch, values);
                }
            }
            Stmt::While { body: nested, .. }
            | Stmt::For { body: nested, .. }
            | Stmt::ForEach { body: nested, .. }
            | Stmt::Try { body: nested, .. } => collect_values(body, nested, values),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::DiagnosticCode;

    /// Whether the rule reports the file that `Выгрузить` hands to `call`.
    fn reported(call: &str, own: &str, modules: &[(&str, &str)]) -> bool {
        let code = format!(
            "Процедура Выгрузить() Экспорт\nИмя = ПолучитьИмяВременногоФайла();\n{call};\nКонецПроцедуры\n{own}"
        );
        reported_in(&code, modules)
    }

    fn reported_in(code: &str, modules: &[(&str, &str)]) -> bool {
        let mut fixture = test_fixture::CfeFixtureBuilder::new("");
        for (name, text) in modules {
            fixture.add_base_module(name, text);
        }
        crate::test_utils::check_with_cfe(code, fixture.build())
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::MissingTemporaryFileDeletion)
    }

    #[test]
    fn a_project_procedure_that_deletes_its_parameter_is_cleanup() {
        for body in [
            "УдалитьФайлы(Путь);",
            "Попытка\nУдалитьФайлы(Путь);\nИсключение\nСбой = Истина;\nКонецПопытки;",
            "Если Путь <> \"\" Тогда\nУдалитьФайлы(Путь);\nКонецЕсли;",
            "ПереместитьФайл(Путь, \"архив\");",
            "Размер = Путь;\nУдалитьФайлы(Путь);",
        ] {
            let own = format!("Процедура Убрать(Путь)\n{body}\nКонецПроцедуры\n");
            assert!(!reported("Убрать(Имя)", &own, &[]), "{own}");

            let common = format!("Процедура Убрать(Путь) Экспорт\n{body}\nКонецПроцедуры\n");
            assert!(!reported("Файлы.Убрать(Имя)", "", &[("Файлы", &common)]), "{common}");
        }
    }

    #[test]
    fn a_chain_of_project_procedures_is_followed() {
        let first = "Процедура Убрать(Путь) Экспорт\nУбрать(Путь);\nСлужебный.Стереть(0, Путь);\nКонецПроцедуры\n";
        let last = "Процедура Стереть(Режим, Путь) Экспорт\nУдалитьФайлы(Путь);\nКонецПроцедуры\n";
        let modules = [("Файлы", first), ("Служебный", last)];
        assert!(!reported("Файлы.Убрать(Имя)", "", &modules));
    }

    #[test]
    fn a_function_that_returns_the_result_of_a_deletion_is_followed() {
        let own = "Функция Убрать(Путь)\nВозврат Стереть(Путь);\nКонецФункции\nФункция Стереть(Путь)\nУдалитьФайлы(Путь);\nВозврат Истина;\nКонецФункции\n";
        assert!(!reported("Готово = Убрать(Имя)", own, &[]));
    }

    #[test]
    fn a_project_procedure_that_does_not_delete_the_file_is_not_cleanup() {
        for body in [
            "Размер = Путь;",
            "Убрать(Путь);",
            "УдалитьФайлы(Другой);",
            "ПереместитьФайл(Другой, Путь);",
            "УдалитьФайлы(Путь);\nЗапись = Новый ЗаписьТекста(Путь);",
            "Путь = \"другой\";\nУдалитьФайлы(Путь);",
            "Попытка\nРазмер = Путь;\nИсключение\nУдалитьФайлы(Путь);\nКонецПопытки;",
        ] {
            let own = format!("Процедура Убрать(Путь, Другой = \"\")\n{body}\nКонецПроцедуры\n");
            assert!(reported("Убрать(Имя)", &own, &[]), "{own}");
        }
        assert!(reported("Убрать(Имя)", "", &[]), "a procedure nobody declares");
    }

    #[test]
    fn a_wrapper_only_on_the_success_path_leaves_the_handler_path_open() {
        let own = "Процедура Убрать(Путь)\nУдалитьФайлы(Путь);\nКонецПроцедуры\n";
        let export = |handler: &str| {
            format!(
                "Процедура Выгрузить(Данные) Экспорт\nИмя = ПолучитьИмяВременногоФайла();\nПопытка\nДанные.Записать(Имя);\nУбрать(Имя);\nИсключение\n{handler}\nКонецПопытки;\nКонецПроцедуры\n{own}"
            )
        };
        assert!(reported_in(&export("Сбой = Истина;"), &[]));
        assert!(!reported_in(&export("Убрать(Имя);"), &[]));
    }
}
