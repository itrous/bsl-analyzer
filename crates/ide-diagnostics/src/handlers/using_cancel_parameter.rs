use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use bsl_metadata::{MdObject, ModuleType};
use hir::{BinaryOp, Body, Expr, ExprIdx, Literal, LocalRange, Stmt};
use rustc_hash::{FxHashMap, FxHashSet};
use stdx::case::{eq_ignore_case, CaseExt};
use syntax::{SyntaxNode, TextRange};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::CodeSmell,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 10,
    activated_by_default: true,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Standard, MetadataTag::Badpractice],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text_list("paramsToTrue"),
        RuleParameter::text_list("paramsToFalse"),
        RuleParameter::boolean("checkEventOnly"),
    ],
};

const DEFAULT_PARAMS_TO_TRUE: &[&str] = &["отказ", "cancel"];
const DEFAULT_PARAMS_TO_FALSE: &[&str] =
    &["стандартнаяобработка", "standardprocessing", "выполнение", "perform"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum MonotonicKind {
    /// Preserves `True` (`Отказ = Истина` or `Отказ = Отказ ИЛИ ...`).
    PreserveTrue,
    /// Preserves `False` (`СтандартнаяОбработка = Ложь` or `СтандартнаяОбработка = СтандартнаяОбработка И ...`).
    PreserveFalse,
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::UsingCancelParameter;
    if ctx.is_disabled_with_metadata(code) || ctx.is_module_code() {
        return;
    }

    let Some(decl) = ctx.decl() else {
        return;
    };
    if decl.params.is_empty() {
        return;
    }

    let params_to_true = normalize_name_set(
        ctx.config.get_string_array(code, "paramsToTrue"),
        DEFAULT_PARAMS_TO_TRUE,
    );
    let params_to_false = normalize_name_set(
        ctx.config.get_string_array(code, "paramsToFalse"),
        DEFAULT_PARAMS_TO_FALSE,
    );
    let check_event_only_opt = ctx.config.get_bool(code, "checkEventOnly");

    let mut is_event: Option<bool> = None;
    let mut tracked: FxHashMap<String, (MonotonicKind, String)> = FxHashMap::default();

    for param in &decl.params {
        let param_name = param.name.as_str();
        let lower = param_name.fold_lower();
        let kind = if params_to_true.contains(&lower) {
            MonotonicKind::PreserveTrue
        } else if params_to_false.contains(&lower) {
            MonotonicKind::PreserveFalse
        } else {
            continue;
        };

        let needs_event = match check_event_only_opt {
            Some(flag) => flag,
            // Preserve backward compatibility for `Отказ`/`Cancel` on any method while gating
            // `СтандартнаяОбработка`/`Выполнить` to confirmed event handlers by default.
            None => kind == MonotonicKind::PreserveFalse,
        };
        if needs_event {
            let confirmed = *is_event
                .get_or_insert_with(|| is_confirmed_event_handler(ctx, decl.name.as_str()));
            if !confirmed {
                continue;
            }
        }

        tracked.insert(lower, (kind, param_name.to_string()));
    }

    if tracked.is_empty() {
        return;
    }

    let infer = ctx.infer();
    if infer.owner_is_dead() {
        return;
    }
    let dead_stmts: FxHashSet<_> = infer.dead_stmts().iter().copied().collect();

    let body = ctx.body();
    let source_map = ctx.source_map();
    let root = ctx.root();
    for (stmt_id, stmt) in body.stmts_iter() {
        if dead_stmts.contains(&stmt_id) {
            continue;
        }
        let Stmt::Assign { target, value } = stmt else {
            continue;
        };
        let Expr::Path(name) = body.expr_idx(*target) else {
            continue;
        };
        let key = name.as_str().fold_lower();
        let Some((kind, param_display)) = tracked.get(&key) else {
            continue;
        };
        if is_valid_monotonic_assignment(body, *value, &key, *kind) {
            continue;
        }
        let Some(stmt_range) = source_map.stmt_range(stmt_id) else {
            continue;
        };
        let range = extend_local_range_with_semicolon(root, stmt_range);
        let message = format_message(&key, param_display);
        if let Some(diag) = crate::simple_hir_diagnostic(code, message, range, ctx) {
            acc.push(diag);
        }
    }
}

fn normalize_name_set(configured: Option<Vec<String>>, defaults: &[&str]) -> FxHashSet<String> {
    match configured {
        Some(list) => {
            list.into_iter().map(|s| s.trim().fold_lower()).filter(|s| !s.is_empty()).collect()
        }
        None => defaults.iter().map(|s| (*s).to_string()).collect(),
    }
}

fn is_confirmed_event_handler(ctx: &BodyContext, method_name: &str) -> bool {
    let metadata = ctx.module_metadata();
    match metadata.module_type {
        ModuleType::FormModule => match metadata.form.as_deref() {
            Some(form) if form.is_managed() => {
                ctx.form_body_shared_sets().bound_event_handlers.contains(&method_name.fold_lower())
            }
            Some(form) => form
                .event_handlers()
                .iter()
                .any(|h| !h.is_unnamed_event() && eq_ignore_case(&h.handler_name, method_name)),
            None => hir::platform_facts::is_managed_form_event_handler(method_name),
        },
        ModuleType::CommonModule => metadata.common_module.as_deref().is_some_and(|cm| {
            ctx.visible_event_subscriptions().iter().any(|sub| {
                sub.parse_handler().is_some_and(|h| {
                    eq_ignore_case(&h.module_name, cm.name())
                        && eq_ignore_case(&h.method_name, method_name)
                })
            })
        }),
        _ => {
            let owner =
                hir::platform_facts::EventModuleOwner::from_metadata(&metadata, || ctx.file_path());
            hir::platform_facts::is_module_event_handler(method_name, owner)
        }
    }
}

fn format_message(key_lower: &str, param_display: &str) -> String {
    if key_lower == "отказ" || key_lower == "cancel" {
        "Неправильное использование параметра \"Отказ\"".to_string()
    } else {
        format!("Неправильное использование параметра \"{param_display}\"")
    }
}

fn is_valid_monotonic_assignment(
    body: &Body,
    value_expr: ExprIdx,
    param_lower: &str,
    kind: MonotonicKind,
) -> bool {
    match body.expr_idx(value_expr) {
        Expr::Ternary { then_expr, else_expr, .. } => {
            is_valid_monotonic_arm(body, *then_expr, param_lower, kind)
                && is_valid_monotonic_arm(body, *else_expr, param_lower, kind)
        }
        Expr::Literal(Literal::Bool(true)) if kind == MonotonicKind::PreserveTrue => true,
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Or } if kind == MonotonicKind::PreserveTrue => {
            expr_preserves_true_param(body, *lhs, param_lower)
                || expr_preserves_true_param(body, *rhs, param_lower)
        }
        Expr::Literal(Literal::Bool(false)) if kind == MonotonicKind::PreserveFalse => true,
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::And } if kind == MonotonicKind::PreserveFalse => {
            expr_preserves_false_param(body, *lhs, param_lower)
                || expr_preserves_false_param(body, *rhs, param_lower)
        }
        _ => false,
    }
}

fn is_valid_monotonic_arm(
    body: &Body,
    expr_id: ExprIdx,
    param_lower: &str,
    kind: MonotonicKind,
) -> bool {
    match body.expr_idx(expr_id) {
        Expr::Path(name) => name.as_str().fold_lower() == param_lower,
        _ => is_valid_monotonic_assignment(body, expr_id, param_lower, kind),
    }
}

fn expr_preserves_true_param(body: &Body, expr_id: ExprIdx, param_lower: &str) -> bool {
    match body.expr_idx(expr_id) {
        Expr::Path(name) => name.as_str().fold_lower() == param_lower,
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::Or } => {
            expr_preserves_true_param(body, *lhs, param_lower)
                || expr_preserves_true_param(body, *rhs, param_lower)
        }
        _ => false,
    }
}

fn expr_preserves_false_param(body: &Body, expr_id: ExprIdx, param_lower: &str) -> bool {
    match body.expr_idx(expr_id) {
        Expr::Path(name) => name.as_str().fold_lower() == param_lower,
        Expr::BinaryOp { lhs, rhs, op: BinaryOp::And } => {
            expr_preserves_false_param(body, *lhs, param_lower)
                || expr_preserves_false_param(body, *rhs, param_lower)
        }
        _ => false,
    }
}

fn extend_local_range_with_semicolon(root: &SyntaxNode, range: LocalRange) -> LocalRange {
    let text_range = range.in_root();
    if let Some(node) =
        root.covering_element(text_range).into_node().filter(|n| n.text_range() == text_range)
    {
        if let Some(semi) = syntax::trailing_semicolon(&node) {
            return LocalRange::of_detached_node(TextRange::new(
                text_range.start(),
                semi.text_range().end(),
            ));
        }
    }
    range
}

#[cfg(test)]
mod tests {
    use crate::test_utils::{
        check_diagnostics_for_with_config, check_diagnostics_snapshot_for,
        check_metadata_diagnostic_with_config, format_diags,
    };
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;
    use std::sync::Arc;

    #[test]
    fn test_cancel_assign_false() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = Ложь;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#"
            UsingCancelParameter @ 2:5..2:18
              message: Неправильное использование параметра "Отказ"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_cancel_assign_true_ok() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = Истина;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_cancel_or_expr_ok() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = Отказ ИЛИ НашаПроверка();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_cancel_expr_or_cancel_ok() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = НашаПроверка() ИЛИ Отказ;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_cancel_and_not_allowed() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = Отказ И НашаПроверка();
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#"
            UsingCancelParameter @ 2:5..2:36
              message: Неправильное использование параметра "Отказ"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_cancel_method_call() {
        let code = r#"Процедура Обработчик(Отказ)
    Отказ = Метод(Отказ);
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#"
            UsingCancelParameter @ 2:5..2:26
              message: Неправильное использование параметра "Отказ"
              severity: Warning"#]],
        );
    }

    #[test]
    fn test_no_cancel_param_no_diagnostic() {
        let code = r#"Процедура Обработчик(Параметр)
    Отказ = Ложь;
КонецПроцедуры"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );
    }

    #[test]
    fn test_standard_processing_and_perform_in_event_handlers() {
        let bad_ru = r#"Процедура ОбработкаПолученияФормы(ВидФормы, Параметры, ВыбраннаяФорма, ДополнительнаяИнформация, СтандартнаяОбработка)
    СтандартнаяОбработка = Истина;
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            bad_ru,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#"
            UsingCancelParameter @ 2:5..2:35
              message: Неправильное использование параметра "СтандартнаяОбработка"
              severity: Warning"#]],
        );

        let good_ru = r#"Процедура ОбработкаПолученияФормы(ВидФормы, Параметры, ВыбраннаяФорма, ДополнительнаяИнформация, СтандартнаяОбработка)
    СтандартнаяОбработка = СтандартнаяОбработка И Условие();
    СтандартнаяОбработка = Ложь;
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            good_ru,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );

        let bad_en = r#"Procedure FormGetProcessing(FormType, Parameters, SelectedForm, AdditionalInformation, StandardProcessing)
    StandardProcessing = True;
EndProcedure"#;
        let diags = check_diagnostics_for_with_config(
            bad_en,
            DiagnosticsConfig::default(),
            DiagnosticCode::UsingCancelParameter,
        );
        assert_eq!(diags.len(), 1, "{diags:?}");

        // Non-event method is NOT flagged by default for СтандартнаяОбработка.
        let ordinary_method = r#"Процедура МояПроцедура(СтандартнаяОбработка)
    СтандартнаяОбработка = Истина;
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(
            ordinary_method,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#""#]],
        );

        // With checkEventOnly = false, ordinary methods are also checked.
        let mut cfg = DiagnosticsConfig::default();
        cfg.parameters.insert(
            DiagnosticCode::UsingCancelParameter,
            serde_json::json!({ "checkEventOnly": false }),
        );
        let diags = check_diagnostics_for_with_config(
            ordinary_method,
            cfg,
            DiagnosticCode::UsingCancelParameter,
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn test_bound_form_event_handler_perform_parameter() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events><Event name="NotificationProcessing">ОбработкаОповещения</Event></Events>
</Form>"#;
        let form = bsl_metadata::xml_parser::parse_form_xml(xml).unwrap();
        let metadata = hir::ModuleMetadata {
            module_type: bsl_metadata::ModuleType::FormModule,
            execution_context: None,
            common_module: None,
            mdo: None,
            register: None,
            command: None,
            form: Some(Arc::new(form)),
            http_service: None,
            web_service: None,
            integration_service: None,
        };
        let code = r#"&НаКлиенте
Процедура ОбработкаОповещения(ИмяСобытия, Выполнение)
    Выполнение = Истина;
КонецПроцедуры"#;
        let diags = check_metadata_diagnostic_with_config(
            metadata,
            code,
            DiagnosticsConfig::default(),
            |_, ctx| crate::body::for_each_body_context(ctx, super::check_body),
        );
        expect![[r#"
            UsingCancelParameter @ 3:5..3:25
              message: Неправильное использование параметра "Выполнение"
              severity: Warning"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn test_common_module_method_with_event_name_is_not_event_without_subscription() {
        let cm = bsl_metadata::CommonModule::builder().name("СлужебныйМодуль").server(true).build();
        let metadata = crate::test_utils::make_common_module_metadata(cm);
        let code = r#"Процедура ОбработкаПолученияФормы(СтандартнаяОбработка) Экспорт
    СтандартнаяОбработка = Истина;
КонецПроцедуры"#;
        let diags = check_metadata_diagnostic_with_config(
            metadata,
            code,
            DiagnosticsConfig::default(),
            |_, ctx| crate::body::for_each_body_context(ctx, super::check_body),
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn test_negated_or_and_conjunction_inside_or_for_params_to_true_are_flagged() {
        let code = r#"Процедура Обработчик(Отказ, Флаг, Условие)
    Отказ = (Не Отказ) ИЛИ Флаг;
    Отказ = (Отказ И Условие) ИЛИ Флаг;
    Отказ = Флаг ИЛИ (Условие ИЛИ Отказ);
КонецПроцедуры"#;
        let diags = check_diagnostics_for_with_config(
            code,
            DiagnosticsConfig::default(),
            DiagnosticCode::UsingCancelParameter,
        );
        assert_eq!(diags.len(), 2, "{diags:?}");
    }

    #[test]
    fn test_trailing_semicolon_across_comment_and_newline() {
        let code =
            "Процедура Обработчик(Отказ)\n    Отказ = Ложь // коммент\n    ;\nКонецПроцедуры";
        let diags = check_diagnostics_for_with_config(
            code,
            DiagnosticsConfig::default(),
            DiagnosticCode::UsingCancelParameter,
        );
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert!(code[usize::from(diags[0].range.start())..usize::from(diags[0].range.end())]
            .ends_with(';'));
    }

    #[test]
    fn test_skips_assignments_in_dead_preprocessor_branch_and_dead_method() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<Form xmlns="http://v8.1c.ru/8.3/xcf/logform" version="2.20">
    <Events><Event name="NotificationProcessing">ОбработкаОповещения</Event></Events>
</Form>"#;
        let code = "&НаКлиенте\nПроцедура ОбработкаОповещения(ИмяСобытия, Выполнение)\n#Если Сервер Тогда\n    Выполнение = Истина;\n#КонецЕсли\nКонецПроцедуры\n\n#Если Сервер Тогда\n&НаКлиенте\nПроцедура Некомпилируемый(Отказ)\n    Отказ = Ложь;\nКонецПроцедуры\n#КонецЕсли";
        let diags: Vec<_> = crate::test_utils::check_form_with_form_xml(code, xml)
            .into_iter()
            .filter(|d| d.code == DiagnosticCode::UsingCancelParameter)
            .collect();
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn test_manager_event_name_in_object_module_is_not_confirmed_event() {
        let metadata = crate::test_utils::make_non_common_module_metadata(
            bsl_metadata::ModuleType::ObjectModule,
        );
        let code = r#"Процедура ОбработкаПолученияФормы(СтандартнаяОбработка)
    СтандартнаяОбработка = Истина;
КонецПроцедуры"#;
        let diags = check_metadata_diagnostic_with_config(
            metadata,
            code,
            DiagnosticsConfig::default(),
            |_, ctx| crate::body::for_each_body_context(ctx, super::check_body),
        );
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn test_document_posting_event_is_not_confirmed_in_catalog_object_module() {
        let mut catalog_meta = crate::test_utils::make_non_common_module_metadata(
            bsl_metadata::ModuleType::ObjectModule,
        );
        catalog_meta.mdo = Some(Arc::new(bsl_metadata::MetadataObject::new(
            bsl_metadata::MdoType::Catalog,
            "Товары",
        )));
        let mut cfg = DiagnosticsConfig::default();
        cfg.parameters.insert(
            DiagnosticCode::UsingCancelParameter,
            serde_json::json!({ "checkEventOnly": true }),
        );
        let code = "Процедура ОбработкаПроведения(Отказ)\n    Отказ = Ложь;\nКонецПроцедуры";
        let diags =
            check_metadata_diagnostic_with_config(catalog_meta, code, cfg.clone(), |_, ctx| {
                crate::body::for_each_body_context(ctx, super::check_body)
            });
        assert!(diags.is_empty(), "{diags:?}");

        let mut doc_meta = crate::test_utils::make_non_common_module_metadata(
            bsl_metadata::ModuleType::ObjectModule,
        );
        doc_meta.mdo = Some(Arc::new(bsl_metadata::MetadataObject::new(
            bsl_metadata::MdoType::Document,
            "Заказ",
        )));
        let diags = check_metadata_diagnostic_with_config(doc_meta, code, cfg, |_, ctx| {
            crate::body::for_each_body_context(ctx, super::check_body)
        });
        assert_eq!(diags.len(), 1, "{diags:?}");
    }

    #[test]
    fn test_monotonic_ternary_assignments_are_allowed_and_resetting_ones_flagged() {
        let ok = r#"Процедура ОбработкаПолученияФормы(Отказ, СтандартнаяОбработка, Условие)
    Отказ = ?(Условие, Истина, Отказ);
    Отказ = ?(Условие, Отказ, Истина);
    СтандартнаяОбработка = ?(Условие, Ложь, СтандартнаяОбработка);
    СтандартнаяОбработка = ?(Условие, СтандартнаяОбработка, Ложь);
КонецПроцедуры"#;
        check_diagnostics_snapshot_for(ok, DiagnosticCode::UsingCancelParameter, expect![[r#""#]]);

        let bad = r#"Процедура ОбработкаПолученияФормы(Отказ, СтандартнаяОбработка, Условие)
    Отказ = ?(Условие, Истина, Ложь);
    СтандартнаяОбработка = ?(Условие, Ложь, Истина);
КонецПроцедуры"#;
        let diags = check_diagnostics_for_with_config(
            bad,
            DiagnosticsConfig::default(),
            DiagnosticCode::UsingCancelParameter,
        );
        assert_eq!(diags.len(), 2, "{diags:?}");
    }

    #[test]
    fn test_fixture_using_cancel_parameter() {
        let code = r#"Функция Обработчик(Параметр1, Параметр2, Отказ, Параметр4)
    Отказ = Истина;
    Возврат А;
КонецФункции

Функция Обработчик(Параметр21, Параметр22, ОТказ, Параметр24)
    Если Истина Тогда
        ОТказ = Ложь; //Раз
        F =1;
    КонецЕсли;
    Возврат А;
КонецФункции

Функция Обработчик(Параметр31, Параметр32, cancEl = Ложь, Параметр34)
    canceL = Метод(cancel); //Два
    F =1;
    Возврат А;
КонецФункции

Функция Обработчик(Параметр41, Параметр42, Параметр43)
    Отказ = Ложь;
    Если  Метод(Отказ) Тогда
        Отказ = Истина;
    КонецЕсли;
     F = Истина;
    Возврат А;
КонецФункции

Функция Обработчик(Параметр51, Параметр52, Параметр53)
    Отказ = Ложь;
    Отказ = Метод(Отказ); //Три
    Возврат А;
КонецФункции

Функция Обработчик(Параметр61, Параметр62, Параметр63)
    Отказ = Метод(Отказ);
    Возврат А;
КонецФункции

Функция Обработчик(Параметр71, Параметр72, Отказ, Параметр73)
    Отказ = Отказ ИЛИ ОбработатьПараметрыЗапуска(ПараметрыЗапуска);
    Отказ = ОбработатьПараметрыЗапуска(ПараметрыЗапуска) ИЛИ Отказ;
    Отказ = ОбработатьПараметрыЗапуска(ПараметрыЗапуска) = Отказ;
    Отказ = ОбработатьПараметрыЗапуска(ПараметрыЗапуска) И Отказ;
    Отказ = Отказ И ОбработатьПараметрыЗапуска(ПараметрыЗапуска);
    Отказ = ОбработатьПараметрыЗапуска(ПараметрыЗапуска) И А И Отказ;

    Отказ = (ОбработатьПараметрыЗапуска(ПараметрыЗапуска) И А) ИЛИ отказ;
    Отказ = Отказ ИЛИ (ОбработатьПараметрыЗапуска(ПараметрыЗапуска) И А);

    Возврат А;
КонецФункции


Процедура Запуститься(т, 0)
КонецПроцедуры


"#;

        check_diagnostics_snapshot_for(
            code,
            DiagnosticCode::UsingCancelParameter,
            expect![[r#"
            UsingCancelParameter @ 8:9..8:22
              message: Неправильное использование параметра "Отказ"
              severity: Warning
            UsingCancelParameter @ 15:5..15:28
              message: Неправильное использование параметра "Отказ"
              severity: Warning
            UsingCancelParameter @ 43:5..43:66
              message: Неправильное использование параметра "Отказ"
              severity: Warning
            UsingCancelParameter @ 44:5..44:66
              message: Неправильное использование параметра "Отказ"
              severity: Warning
            UsingCancelParameter @ 45:5..45:66
              message: Неправильное использование параметра "Отказ"
              severity: Warning
            UsingCancelParameter @ 46:5..46:70
              message: Неправильное использование параметра "Отказ"
              severity: Warning"#]],
        );
    }
}
