use std::cell::OnceCell;

use bsl_metadata::ModuleType;
use hir::dataflow::temp_resource::address::{unreleased_reads, AddressCall, AddressProvider};
use hir::{BareNameOrigin, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult, LocalRange};
use rustc_hash::FxHashSet;
use stdx::case::eq_ignore_case;

use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Critical,
    scope: DiagnosticScope::All,
    modules: &[],
    minutes_to_fix: 3,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Performance, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
};

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::MissingTempStorageDeletion;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let names = Names {
        ctx,
        inference: ctx.infer(),
        owned_objects: OnceCell::new(),
        uuid_args: OnceCell::new(),
    };
    let Some(reads) = unreleased_reads(ctx.body(), &ctx.cfg(), &names) else { return };
    let mut ranges: Vec<LocalRange> = reads
        .into_iter()
        .filter_map(|read| ctx.source_map().expr_range(ExprId::from_idx(read)))
        .collect();
    ranges.sort_by_key(|range| range.start());
    ranges.dedup();

    acc.extend(ranges.into_iter().map(|range| Diagnostic {
        code,
        message: "Нужно добавить удаление данных из временного хранилища после использования, вызвав \"УдалитьИзВременногоХранилища\"".to_string(),
        severity: ctx.severity(code),
        range,
        tags: ctx.tags(code),
        fixes: vec![],
    }));
}

const READ: [&str; 2] = ["ПолучитьИзВременногоХранилища", "GetFromTempStorage"];
const DELETE: [&str; 2] = ["УдалитьИзВременногоХранилища", "DeleteFromTempStorage"];
const PUT: [&str; 2] = ["ПоместитьВоВременноеХранилище", "PutToTempStorage"];
const ADDRESS_CHECKS: [&str; 2] = ["ЭтоАдресВременногоХранилища", "IsTempStorageURL"];
const FILLED_CHECKS: [&str; 2] = ["ЗначениеЗаполнено", "ValueIsFilled"];
/// The data of a report's details stay in use by the details description, not by its reader.
const DETAILS_DESCRIPTION: [&str; 2] =
    ["ОписаниеОбработкиРасшифровкиКомпоновкиДанных", "DataCompositionDetailsProcessDescription"];
const UUID_TYPE: [&str; 2] = ["УникальныйИдентификатор", "UUID"];

/// What the opener passed to the form. Like an argument of a method, it is not the form's state.
fn is_form_parameters(name: &str) -> bool {
    ["Параметры", "Parameters"].iter().any(|parameters| eq_ignore_case(name, parameters))
}

/// The names of the body as inference and the platform catalogue know them.
struct Names<'a, 'c> {
    ctx: &'a BodyContext<'c>,
    inference: InferOwnerResult,
    owned_objects: OnceCell<FxHashSet<ExprId>>,
    uuid_args: OnceCell<FxHashSet<ExprId>>,
}

impl Names<'_, '_> {
    fn is_uuid(&self, expr: ExprIdx) -> bool {
        if matches!(self.ctx.body().expr_idx(expr), Expr::New { .. }) {
            return true;
        }
        let uuids = self.uuid_args.get_or_init(|| {
            let body = self.ctx.body();
            let args: Vec<ExprId> = body
                .exprs_iter()
                .filter_map(|(_, expr)| {
                    let Expr::Call { callee, args } = expr else { return None };
                    let Expr::Path(name) = body.expr_idx(*callee) else { return None };
                    PUT.iter()
                        .any(|put| eq_ignore_case(name.as_str(), put))
                        .then(|| args.get(1).copied().map(ExprId::from_idx))
                        .flatten()
                })
                .collect();
            self.ctx.platform_object_exprs(&args, UUID_TYPE)
        });
        uuids.contains(&ExprId::from_idx(expr))
    }
    fn origin(&self, name: ExprIdx) -> Option<BareNameOrigin> {
        let name = ExprId::from_idx(name);
        // The target of an assignment is not a read, so inference keeps its origin apart.
        self.inference.bare_name_read_origin(name).or_else(|| {
            match self.inference.assignment_target_resolution(name) {
                Some(hir::BareNameResolution::Resolved { origin, .. }) => Some(*origin),
                _ => None,
            }
        })
    }
}

impl AddressProvider for Names<'_, '_> {
    fn call(&self, call: ExprIdx) -> Option<AddressCall> {
        let body = self.ctx.body();
        let Expr::Call { callee, args } = body.expr_idx(call) else { return None };
        let Expr::Path(function) = body.expr_idx(*callee) else { return None };
        // A name inference found no declaration for stays the platform's, so the rule also
        // works in a module opened without its configuration.
        let callee = self.ctx.source_map().expr_range(ExprId::from_idx(*callee))?;
        if self.ctx.user_call_modules().contains_key(&callee) {
            return None;
        }
        let is = |names: &[&str]| names.iter().any(|name| eq_ignore_case(function.as_str(), name));
        if is(&PUT) {
            let Some(&arg) = args.get(1) else {
                return Some(AddressCall::Allocate);
            };
            return Some(if self.is_uuid(arg) {
                AddressCall::Allocate
            } else {
                AddressCall::Put(arg)
            });
        }
        let address = *args.first()?;
        if is(&READ) {
            Some(AddressCall::Read(address))
        } else if is(&DELETE) {
            Some(AddressCall::Release(address))
        } else if is(&ADDRESS_CHECKS) {
            Some(AddressCall::Check { address, proves_address: true })
        } else if is(&FILLED_CHECKS) {
            Some(AddressCall::Check { address, proves_address: false })
        } else {
            None
        }
    }

    fn is_state(&self, name: ExprIdx) -> bool {
        match self.origin(name) {
            Some(BareNameOrigin::FormMember) => {
                !matches!(self.ctx.body().expr_idx(name), Expr::Path(p) if is_form_parameters(p.as_str()))
            }
            Some(BareNameOrigin::ObjectMember | BareNameOrigin::GlobalExport) => true,
            // A module variable, unless a declaration of the body hides it.
            Some(BareNameOrigin::UserBinding) => {
                let body = self.ctx.body();
                let Expr::Path(name) = body.expr_idx(name) else { return false };
                self.ctx.interface_variable_named(name).is_some()
                    && (self.ctx.is_module_code()
                        || !body.bindings_iter().any(|(_, binding)| {
                            eq_ignore_case(binding.name.as_str(), name.as_str())
                        }))
            }
            _ => false,
        }
    }

    fn is_state_member(&self, object: ExprIdx, member: &str) -> bool {
        if self.origin(object) != Some(BareNameOrigin::SelfName) {
            return false;
        }
        let in_form = self.ctx.module_metadata().module_type == ModuleType::FormModule;
        !(in_form && is_form_parameters(member))
    }

    fn owns_addresses(&self, object: ExprIdx) -> bool {
        let owned = self.owned_objects.get_or_init(|| {
            let bases: Vec<ExprId> = self
                .ctx
                .body()
                .exprs_iter()
                .filter_map(|(_, expr)| match expr {
                    Expr::Field { base, .. } => Some(ExprId::from_idx(*base)),
                    _ => None,
                })
                .collect();
            self.ctx.platform_object_exprs(&bases, DETAILS_DESCRIPTION)
        });
        owned.contains(&ExprId::from_idx(object))
    }
}

#[cfg(test)]
mod address_tests;

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::*;
    use crate::DiagnosticsConfig;
    use expect_test::expect;

    #[test]
    fn test_missing_temp_storage_deletion() {
        let code = "&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Ошибка(АдресТоваровВХранилище)\n\n    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); // ошибка\n    Объект.Товары.Загрузить(ПодобранныеТовары);\n\nКонецПроцедуры \n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Ошибка2(АдресТоваровВХранилище)\n\n    УдалитьИзВременногоХранилища(АдресТоваровВХранилище);\n\n    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); // ошибка\n    Объект.Товары.Загрузить(ПодобранныеТовары);\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Ошибка3(АдресТоваровВХранилище)\n\n    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); //ошибка\n    Объект.Товары.Загрузить(ПодобранныеТовары);\n\n    Если Истина Тогда\n        УдалитьИзВременногоХранилища(ДругойАдрес);\n    КонецЕсли;\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ЕдинственныйВызовВМетоде(АдресТоваровВХранилище)\n\n    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); //ошибка\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Успешно()\n\n    Адрес = \"\";\n    ОбщийМодуль.ПолучитьАдрес(Адрес);\n\n    ПодобранныеТовары = ПолучитьИзВременногоХранилища(Адрес); // не ошибка\n    Результат = ПодобранныеТовары.ВыгрузитьКолонку(\"Наименование\");\n\n    УдалитьИзВременногоХранилища(Адрес);\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Успешно1()\n\n    Адрес = \"\";\n    Попытка\n        ОбщийМодуль.ПолучитьАдрес(Адрес);\n\n        ПодобранныеТовары = ПолучитьИзВременногоХранилища(Адрес); // не ошибка\n        Результат = ПодобранныеТовары.ВыгрузитьКолонку(\"Наименование\");\n\n        УдалитьИзВременногоХранилища(Адрес);\n    Исключение\n    КонецПопытки;\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Успешно2(АдресТоваровВХранилище)\n\n    Если Истина Тогда\n\t    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); // не ошибка\n        Объект.Товары.Загрузить(ПодобранныеТовары);\n    КонецЕсли;\n\n    УдалитьИзВременногоХранилища(АдресТоваровВХранилище);\n\nКонецПроцедуры\n\n&НаСервере\nПроцедура ПолучитьТоварыИзХранилища_Успешно3(АдресТоваровВХранилище)\n\n    Если Истина Тогда\n\t    ПодобранныеТовары = ПолучитьИзВременногоХранилища(АдресТоваровВХранилище); // не ошибка\n        Объект.Товары.Загрузить(ПодобранныеТовары);\n    КонецЕсли;\n\n    Если Истина Тогда\n        УдалитьИзВременногоХранилища(АдресТоваровВХранилище);\n    КонецЕсли;\n\nКонецПроцедуры\n\n&НаКлиенте\nПроцедура ПриЗавершенииПоискаНастроек(Результат, ДополнительныеПараметры) Экспорт\n\n\tЕсли Результат = Неопределено Тогда // Пользователь отменил задание.\n\t\tВозврат;\n\tКонецЕсли;\n\n\tЕсли Результат.Статус = \"Ошибка\" Тогда\n\t\tВызватьИсключение Результат.КраткоеПредставлениеОшибки;\n\tКонецЕсли;\n\n\tНастройки = ПолучитьИзВременногоХранилища(Результат.АдресРезультата); // не ошибка\n\tУдалитьИзВременногоХранилища(Результат.АдресРезультата);\n\tУстановитьНастройкиУчетнойЗаписи(Настройки);\n\nКонецПроцедуры\n";
        let config = DiagnosticsConfig::all_enabled();
        let diagnostics = check_body_diagnostic_with_config(code, config, check_body);

        expect![[r#"
            MissingTempStorageDeletion @ 4:25..4:78
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning
            MissingTempStorageDeletion @ 14:25..14:78
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning
            MissingTempStorageDeletion @ 22:25..22:78
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning
            MissingTempStorageDeletion @ 34:25..34:78
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning
            MissingTempStorageDeletion @ 83:26..83:79
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_structural_equality() {
        let code = r#"
Процедура Тест()
    Настройки = ПолучитьИзВременногоХранилища(Результат.АдресРезультата);
    УдалитьИзВременногоХранилища(Результат.АдресРезультата);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_different_parameters() {
        let code = r#"
Процедура Тест()
    Данные = ПолучитьИзВременногоХранилища(АдресТоваров);
    УдалитьИзВременногоХранилища(ДругойАдрес);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 3:14..3:57
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_bilingual() {
        let code = r#"
Procedure Test()
    Data = GetFromTempStorage(Address);
    DeleteFromTempStorage(Address);
EndProcedure
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_simple_valid_case() {
        let code = r#"
Процедура Тест()
    Адрес = "";
    Данные = ПолучитьИзВременногоХранилища(Адрес);
    ОбработатьДанные(Данные);
    УдалитьИзВременногоХранилища(Адрес);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_simple_invalid_case() {
        let code = r#"
Процедура Тест()
    Адрес = "";
    Данные = ПолучитьИзВременногоХранилища(Адрес);
    ОбработатьДанные(Данные);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 4:14..4:50
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_delete_before_get() {
        let code = r#"
Процедура Тест()
    Адрес = "";
    УдалитьИзВременногоХранилища(Адрес);
    Данные = ПолучитьИзВременногоХранилища(Адрес);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 5:14..5:50
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_case_insensitive() {
        let code = r#"
Процедура Тест()
    Адрес = "";
    Данные = ПОЛУЧИТЬИЗВРЕМЕННОГОХРАНИЛИЩА(адрес);
    ОбработатьДанные(Данные);
    удалитьизвременногохранилища(АДРЕС);
КонецПроцедуры
        "#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            0,
            "Should handle case-insensitive method names and parameters"
        );
    }

    #[test]
    fn test_get_in_branch_delete_in_separate_branch_leaks() {
        let code = r#"
Процедура Тест(Адрес, Условие1, Условие2)
    Если Условие1 Тогда
        Данные = ПолучитьИзВременногоХранилища(Адрес);
        ОбработатьДанные(Данные);
    КонецЕсли;

    Если Условие2 Тогда
        УдалитьИзВременногоХранилища(Адрес);
    КонецЕсли;
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 4:18..4:54
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_get_then_return_then_delete_leaks() {
        let code = r#"
Процедура Тест(Адрес)
    Данные = ПолучитьИзВременногоХранилища(Адрес);
    ОбработатьДанные(Данные);
    Возврат;
    УдалитьИзВременногоХранилища(Адрес);
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 3:14..3:50
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_nested_get_inside_outer_call_leaks() {
        let code = r#"
Процедура Тест(Адрес)
    СохранитьВ(ПолучитьИзВременногоХранилища(Адрес));
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 3:16..3:52
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_get_inside_if_condition_leaks() {
        let code = r#"
Процедура Тест(Адрес)
    Если ПолучитьИзВременногоХранилища(Адрес) <> Неопределено Тогда
        ВыполнитьДействие();
    КонецЕсли;
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 3:10..3:46
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_get_with_unsupported_arg_shape_leaks() {
        let code = r#"
Процедура Тест(Условие, А, Б)
    Данные = ПолучитьИзВременногоХранилища(?(Условие, А, Б));
    ОбработатьДанные(Данные);
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#"
            MissingTempStorageDeletion @ 3:14..3:61
              message: Нужно добавить удаление данных из временного хранилища после использования, вызвав "УдалитьИзВременногоХранилища"
              severity: Warning"#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    fn test_get_with_call_arg_pairs_with_matching_delete() {
        let code = r#"
Процедура Тест()
    Данные = ПолучитьИзВременногоХранилища(ПолучитьАдрес());
    ОбработатьДанные(Данные);
    УдалитьИзВременногоХранилища(ПолучитьАдрес());
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diagnostics));
    }

    #[test]
    #[ignore = "requires constant-folding of `Если Истина Тогда` guards (Plan §7 risk #3, deferred track)"]
    fn test_constant_true_guarded_cleanup_no_false_positive() {
        let code = r#"
Процедура Тест(Адрес)
    Если Истина Тогда
        Данные = ПолучитьИзВременногоХранилища(Адрес);
        ОбработатьДанные(Данные);
    КонецЕсли;
    Если Истина Тогда
        УдалитьИзВременногоХранилища(Адрес);
    КонецЕсли;
КонецПроцедуры
"#;
        let diagnostics = check_body_diagnostic(code, check_body);
        assert_eq!(
            diagnostics.len(),
            0,
            "constant-true guards must be folded — both branches always execute at runtime, \
             so the Delete is unconditionally reachable from the Get",
        );
    }
}
