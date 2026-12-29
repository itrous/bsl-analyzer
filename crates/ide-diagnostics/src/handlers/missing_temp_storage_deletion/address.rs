//! Who owns an address of the temporary storage and under which names a body holds it.

use super::{canonicalize_expr, is_delete_from_temp_storage, CanonExpr};
use crate::BodyContext;
use hir::{
    AnnotationKind, BareNameOrigin, Body, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult,
    Name, Stmt,
};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{eq_ignore_case, CaseExt};

const DETAILS_DESCRIPTION: [&str; 2] =
    ["ОписаниеОбработкиРасшифровкиКомпоновкиДанных", "DataCompositionDetailsProcessDescription"];

/// `target = value`.
struct Assignment {
    /// Where the value has been computed: only then the target changes.
    at: u32,
    place: ExprIdx,
    target: CanonExpr,
    value: ExprIdx,
    /// The value as a name: the statement copies an address then.
    source: Option<CanonExpr>,
}

/// What a body does with addresses besides reading and deleting them.
#[derive(Default)]
pub(super) struct Addresses {
    /// Reads of an address that outlives the body.
    pub(super) kept: FxHashSet<ExprIdx>,
    /// Expressions after which the address in question needs no deletion, by its names.
    pub(super) released: FxHashMap<ExprIdx, Vec<CanonExpr>>,
}

/// `reads` and `deletions` are the calls of the storage functions with their address argument.
pub(super) fn addresses(
    ctx: &BodyContext,
    reads: &[(ExprIdx, ExprIdx)],
    deletions: &[(ExprIdx, ExprIdx)],
) -> Addresses {
    let mut result = Addresses::default();
    if reads.is_empty() {
        return result;
    }
    let body = ctx.body();
    let names = Names { ctx, body, inference: ctx.infer(), assignments: assignments(ctx) };

    for &(call, address) in reads {
        if names.is_kept(call, address) {
            result.kept.insert(call);
        }
    }
    for &(call, address) in deletions {
        let Some(address) = canonicalize_expr(body, address) else { continue };
        let copies = names.copies(&address, names.start(call), reads);
        result.released.insert(call, copies);
    }
    for (_, stmt) in body.stmts_iter() {
        match stmt {
            // The caller becomes responsible for an address it receives.
            Stmt::Return { value: Some(value) } => {
                if let Some(address) = name_of(body, *value) {
                    result.released.entry(*value).or_default().push(address);
                }
            }
            Stmt::If(branches) => {
                let Some(address) = checked_address(body, branches.condition) else { continue };
                // A branch or an exit before the deletion could skip it.
                let deleted = branches
                    .then_branch
                    .iter()
                    .map(|&stmt| body.stmt_idx(stmt))
                    .take_while(|stmt| matches!(stmt, Stmt::Expr(_) | Stmt::Assign { .. }))
                    .any(|stmt| {
                        matches!(stmt, Stmt::Expr(call)
                            if deleted_address(body, *call).as_ref() == Some(&address))
                    });
                if deleted {
                    let at = names.start(branches.condition);
                    let mut released = names.copies(&address, at, reads);
                    released.push(address);
                    result.released.insert(branches.condition, released);
                }
            }
            _ => {}
        }
    }
    result
}

struct Names<'a, 'c> {
    ctx: &'a BodyContext<'c>,
    body: &'a Body,
    inference: InferOwnerResult,
    assignments: Vec<Assignment>,
}

impl Names<'_, '_> {
    fn start(&self, expr: ExprIdx) -> u32 {
        start(self.ctx, expr)
    }

    /// The address read by `call` stays in use after the body: the state of the module holds it,
    /// or a description of details that another object fills. Once the body puts another address
    /// in its place, nobody else can delete the previous one, so it is not kept.
    fn is_kept(&self, call: ExprIdx, address: ExprIdx) -> bool {
        if self.outlives_body(address) {
            return name_of(self.body, address)
                .is_some_and(|name| !self.is_replaced(&name, self.start(call), u32::MAX));
        }
        let Some(name) = name_of(self.body, address) else { return false };
        let at = self.start(call);
        self.assignments.iter().any(|assignment| {
            let Some(source) = &assignment.source else { return false };
            if *source == name {
                // The body stores the address it read in the state.
                self.outlives_body(assignment.place)
                    && !self.is_replaced(&name, at.min(assignment.at), at.max(assignment.at))
                    && !self.is_replaced(&assignment.target, assignment.at, u32::MAX)
            } else {
                assignment.target == name
                    && self.is_assigned_once(&name)
                    && self.outlives_body(assignment.value)
                    && !self.is_replaced(source, assignment.at, u32::MAX)
            }
        })
    }

    /// Other names of the address that `address` holds at `at`.
    fn copies(&self, address: &str, at: u32, reads: &[(ExprIdx, ExprIdx)]) -> Vec<CanonExpr> {
        let mut copies = Vec::new();
        for assignment in &self.assignments {
            let Some(source) = &assignment.source else { continue };
            if !self.is_assigned_once(&assignment.target) {
                continue;
            }
            if assignment.target == address {
                let read_later = reads.iter().any(|&(call, read)| {
                    name_of(self.body, read).as_ref() == Some(source)
                        && self.is_replaced(source, assignment.at, self.start(call))
                });
                if !read_later {
                    copies.push(source.clone());
                }
            } else if source == address && !self.is_replaced(source, assignment.at, at) {
                copies.push(assignment.target.clone());
            }
        }
        copies
    }

    fn is_assigned_once(&self, name: &str) -> bool {
        self.assignments.iter().filter(|assignment| assignment.target == name).count() == 1
            && !self.body.params().any(|param| {
                let param = self.body.binding(param).name.as_str().fold_lower();
                name.strip_prefix("p:") == Some(param.as_str())
            })
    }

    /// Whether `name` gets another address between the positions. A value placed at the address
    /// that is there already, `Адрес = ПоместитьВоВременноеХранилище(Данные, Адрес)`, keeps it.
    fn is_replaced(&self, name: &str, after: u32, before: u32) -> bool {
        self.assignments.iter().any(|assignment| {
            assignment.at > after
                && assignment.at < before
                && assignment.target == name
                && !self.is_placed_at(assignment.value, name)
        })
    }

    fn is_placed_at(&self, value: ExprIdx, name: &str) -> bool {
        let Expr::Call { callee, args } = self.body.expr_idx(value) else { return false };
        matches!(self.body.expr_idx(*callee), Expr::Path(function)
            if is_one_of(function.as_str(), ["ПоместитьВоВременноеХранилище", "PutToTempStorage"]))
            && args.get(1).is_some_and(|&arg| name_of(self.body, arg).as_deref() == Some(name))
    }

    /// The name is a part of the module's state, or a field of a description of details.
    fn outlives_body(&self, address: ExprIdx) -> bool {
        let mut expr = address;
        loop {
            match self.body.expr_idx(expr) {
                Expr::Field { base, .. } => {
                    if self.is_details_description(*base) {
                        return true;
                    }
                    expr = *base;
                }
                Expr::Index { base, .. } => expr = *base,
                Expr::Path(_) => return self.is_state(expr),
                _ => return false,
            }
        }
    }

    fn is_details_description(&self, expr: ExprIdx) -> bool {
        let inferred = self.inference.type_id_of_expr(ExprId::from_idx(expr)).is_some_and(|ty| {
            let name = self.ctx.kernel_type_display(ty, base_db::Locale::Ru);
            is_one_of(&name, DETAILS_DESCRIPTION)
        });
        inferred || self.is_documented_details_description(expr)
    }

    /// Inference does not carry the documented type of a parameter into the method's own body.
    fn is_documented_details_description(&self, expr: ExprIdx) -> bool {
        let Expr::Path(name) = self.body.expr_idx(expr) else { return false };
        let Some(docs) = self.ctx.decl().and_then(|decl| decl.docs.as_ref()) else { return false };
        let is_param = self
            .body
            .params()
            .any(|param| eq_ignore_case(self.body.binding(param).name.as_str(), name.as_str()));
        is_param
            && !name_of(self.body, expr).is_some_and(|name| self.is_replaced(&name, 0, u32::MAX))
            && docs
                .parameters
                .iter()
                .filter(|param| eq_ignore_case(&param.name, name.as_str()))
                .any(|param| {
                    matches!(param.types.as_slice(), [ty]
                        if is_one_of(&ty.name, DETAILS_DESCRIPTION))
                })
    }

    /// An attribute of the form or the object, the object itself or a module variable.
    fn is_state(&self, expr: ExprIdx) -> bool {
        let Expr::Path(name) = self.body.expr_idx(expr) else { return false };
        let is_own = self
            .body
            .bindings_iter()
            .any(|(_, binding)| eq_ignore_case(binding.name.as_str(), name.as_str()));
        // Inference takes an attribute for a local once the body has assigned it.
        if !is_own && self.is_form_attribute(name) {
            return true;
        }
        let expr = ExprId::from_idx(expr);
        // An assignment target is not a read, so inference keeps its origin apart.
        let origin = self.inference.bare_name_read_origin(expr).or_else(|| {
            match self.inference.assignment_target_resolution(expr) {
                Some(hir::BareNameResolution::Resolved { origin, .. }) => Some(*origin),
                _ => None,
            }
        });
        match origin {
            Some(
                BareNameOrigin::FormMember
                | BareNameOrigin::ObjectMember
                | BareNameOrigin::SelfName
                | BareNameOrigin::GlobalExport,
            ) => true,
            Some(BareNameOrigin::UserBinding) => {
                self.ctx.interface_variable_named(name).is_some()
                    && (self.ctx.is_module_code() || !is_own)
            }
            _ => false,
        }
    }

    fn is_form_attribute(&self, name: &Name) -> bool {
        let without_form = self.ctx.decl().is_some_and(|decl| {
            decl.directives.iter().any(|directive| {
                matches!(
                    directive,
                    AnnotationKind::AtServerNoContext | AnnotationKind::AtClientAtServerNoContext
                )
            })
        });
        !without_form
            && self
                .ctx
                .module_metadata()
                .form
                .as_ref()
                .is_some_and(|form| form.find_attribute(name.as_str()).is_some())
    }
}

fn assignments(ctx: &BodyContext) -> Vec<Assignment> {
    let body = ctx.body();
    body.stmts_iter()
        .filter_map(|(_, stmt)| {
            let Stmt::Assign { target, value } = stmt else { return None };
            Some(Assignment {
                at: end(ctx, *value),
                place: *target,
                target: name_of(body, *target)?,
                value: *value,
                source: name_of(body, *value),
            })
        })
        .collect()
}

fn start(ctx: &BodyContext, expr: ExprIdx) -> u32 {
    let range = ctx.source_map().expr_range(ExprId::from_idx(expr));
    range.map_or(0, |range| range.in_root().start().into())
}

fn end(ctx: &BodyContext, expr: ExprIdx) -> u32 {
    let range = ctx.source_map().expr_range(ExprId::from_idx(expr));
    range.map_or(0, |range| range.in_root().end().into())
}

/// A name, a field or an element: the places that can hold an address.
fn name_of(body: &Body, expr: ExprIdx) -> Option<CanonExpr> {
    match body.expr_idx(expr) {
        Expr::Path(_) | Expr::Field { .. } | Expr::Index { .. } => canonicalize_expr(body, expr),
        _ => None,
    }
}

/// `ЭтоАдресВременногоХранилища(Адрес)` or `ЗначениеЗаполнено(Адрес)`: when it does not hold,
/// there is nothing to delete.
fn checked_address(body: &Body, condition: ExprIdx) -> Option<CanonExpr> {
    let Expr::Call { callee, args } = body.expr_idx(condition) else { return None };
    let Expr::Path(function) = body.expr_idx(*callee) else { return None };
    let checks =
        ["ЭтоАдресВременногоХранилища", "IsTempStorageURL", "ЗначениеЗаполнено", "ValueIsFilled"];
    is_one_of(function.as_str(), checks).then(|| name_of(body, *args.first()?)).flatten()
}

fn deleted_address(body: &Body, call: ExprIdx) -> Option<CanonExpr> {
    let Expr::Call { callee, args } = body.expr_idx(call) else { return None };
    let Expr::Path(function) = body.expr_idx(*callee) else { return None };
    is_delete_from_temp_storage(function.as_str())
        .then(|| canonicalize_expr(body, *args.first()?))
        .flatten()
}

fn is_one_of<const N: usize>(name: &str, names: [&str; N]) -> bool {
    names.iter().any(|known| eq_ignore_case(name, known))
}

#[cfg(test)]
mod tests {
    use crate::DiagnosticCode;

    /// How many reads the rule reports in a form module with the attributes `АдресСхемы` and
    /// `Настройки` and the module variable `Кэш`.
    fn reported(params: &str, body: &str) -> usize {
        let source =
            format!("Перем Кэш;\n&НаСервере\nФункция Прочитать({params})\n{body}\nКонецФункции\n");
        reported_in(&source)
    }

    fn reported_in(source: &str) -> usize {
        let form = r#"<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.10"><Attributes><Attribute name="АдресСхемы" id="1"/><Attribute name="Настройки" id="2"/></Attributes></Form>"#;
        crate::test_utils::check_form_with_form_xml(source, form)
            .iter()
            .filter(|diagnostic| diagnostic.code == DiagnosticCode::MissingTempStorageDeletion)
            .count()
    }

    #[test]
    fn an_address_kept_in_the_state_of_the_form_is_not_reported() {
        for body in [
            "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);",
            "Схема = ПолучитьИзВременногоХранилища(Настройки.АдресСхемы);",
            "Схема = ПолучитьИзВременногоХранилища(ЭтотОбъект.АдресСхемы);",
            "Схема = ПолучитьИзВременногоХранилища(Кэш);",
            "АдресСхемы = Новый Структура;\nСхема = ПолучитьИзВременногоХранилища(АдресСхемы);",
            "Адрес = АдресСхемы;\nСхема = ПолучитьИзВременногоХранилища(Адрес);",
            "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);\nАдресСхемы = ПоместитьВоВременноеХранилище(Схема, АдресСхемы);",
        ] {
            assert_eq!(reported("", body), 0, "{body}");
        }
        for body in [
            "Схема = ПолучитьИзВременногоХранилища(Адрес);\nАдресСхемы = Адрес;",
            "АдресСхемы = Адрес;\nСхема = ПолучитьИзВременногоХранилища(Адрес);",
            "Схема = ПолучитьИзВременногоХранилища(Адрес);\nВозврат Адрес;",
        ] {
            assert_eq!(reported("Адрес", body), 0, "{body}");
        }
    }

    #[test]
    fn an_address_nobody_keeps_is_reported() {
        for body in [
            "Схема = ПолучитьИзВременногоХранилища(Адрес);",
            "Схема = ПолучитьИзВременногоХранилища(Адрес.Хранение);",
            "Копия = Адрес;\nСхема = ПолучитьИзВременногоХранилища(Копия);",
            // A parameter hides the module variable of the same name.
            "Схема = ПолучитьИзВременногоХранилища(Кэш);",
        ] {
            assert_eq!(reported("Адрес, Кэш", body), 1, "{body}");
        }
    }

    #[test]
    fn a_method_without_the_form_sees_no_attributes() {
        let source = "&НаСервереБезКонтекста\nПроцедура Прочитать()\nАдресСхемы = \"\";\nСхема = ПолучитьИзВременногоХранилища(АдресСхемы);\nКонецПроцедуры\n";
        assert_eq!(reported_in(source), 1);
    }

    #[test]
    fn a_replaced_address_of_the_state_has_to_be_deleted() {
        let read = "Схема = ПолучитьИзВременногоХранилища(АдресСхемы);";
        let put =
            "АдресСхемы = ПоместитьВоВременноеХранилище(Схема, Новый УникальныйИдентификатор);";
        assert_eq!(reported("", &format!("{read}\n{put}")), 1);

        for delete in [
            "УдалитьИзВременногоХранилища(Прежний);",
            "Если ЭтоАдресВременногоХранилища(Прежний) Тогда\nУдалитьИзВременногоХранилища(Прежний);\nКонецЕсли;",
        ] {
            let body = format!("Прежний = АдресСхемы;\n{read}\n{put}\n{delete}");
            assert_eq!(reported("", &body), 0, "{body}");
        }
        let late = format!(
            "Прежний = АдресСхемы;\n{put}\n{read}\n{put}\nУдалитьИзВременногоХранилища(Прежний);"
        );
        assert_eq!(reported("", &late), 1, "the copy names an earlier address");
    }

    #[test]
    fn a_deletion_under_a_check_of_the_same_address_is_enough() {
        let read = "Данные = ПолучитьИзВременногоХранилища(Адрес);";
        for (check, count) in [
            ("ЭтоАдресВременногоХранилища(Адрес)", 0),
            ("ЗначениеЗаполнено(Адрес)", 0),
            ("ЗначениеЗаполнено(Данные)", 1),
            ("Данные = Неопределено", 1),
        ] {
            let body = format!(
                "{read}\nЕсли {check} Тогда\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;"
            );
            assert_eq!(reported("Адрес", &body), count, "{body}");
        }
        let body = format!(
            "{read}\nЕсли ЗначениеЗаполнено(Адрес) Тогда\nЕсли Данные = 1 Тогда\nВозврат 0;\nКонецЕсли;\nУдалитьИзВременногоХранилища(Адрес);\nКонецЕсли;"
        );
        assert_eq!(reported("Адрес", &body), 1, "the early return skips the deletion");
    }

    #[test]
    fn the_data_of_a_details_description_belongs_to_the_description() {
        let body = "Расшифровка = Новый ОписаниеОбработкиРасшифровкиКомпоновкиДанных(Адрес, Код, Настройки);\nДанные = ПолучитьИзВременногоХранилища(Расшифровка.Данные);";
        assert_eq!(reported("Адрес, Код", body), 0);

        for (ty, count) in [
            ("ОписаниеОбработкиРасшифровкиКомпоновкиДанных", 0),
            ("Структура", 1),
            ("Произвольный", 1),
        ] {
            let source = format!(
                "// Читает данные расшифровки.\n//\n// Параметры:\n//  Расшифровка - {ty} - описание расшифровки\n//\n&НаСервере\nПроцедура Прочитать(Расшифровка)\nДанные = ПолучитьИзВременногоХранилища(Расшифровка.Данные);\nКонецПроцедуры\n"
            );
            assert_eq!(reported_in(&source), count, "{ty}");
        }
    }
}
