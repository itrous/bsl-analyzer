use crate::define_metadata;
use crate::metadata::*;
use crate::{BodyContext, Diagnostic, DiagnosticCode};
use hir::{
    Body, BodyEvents, Expr, ExprId, ExprIdx, IdConversion, InferOwnerResult, LocalRange,
    StaticStringValue, Stmt,
};
use rustc_hash::FxHashSet;
use stdx::case::{eq_ignore_case, CaseExt};

pub const METADATA: DiagnosticMetadata = define_metadata! {
    diagnostic_type: DiagnosticType::Error,
    severity: DiagnosticSeverityLevel::Major,
    scope: DiagnosticScope::Bsl,
    modules: &[],
    minutes_to_fix: 2,
    activated_by_default: false,
    compatibility_mode: DiagnosticCompatibilityMode::Undefined,
    tags: &[MetadataTag::Suspicious, MetadataTag::Unpredictable],
    can_locate_on_project: false,
    extra_min_for_complexity: 0.0,
    lsp_severity_override: "",
    parameters: &[
        RuleParameter::text_list("templateFunctions"),
    ],
};

const DEFAULT_TEMPLATE_FUNCTIONS: &[&str] = &[
    "СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку",
    "StringFunctionsClientServer.SubstituteParametersInString",
];

const MAX_BSP_PARAMS: usize = 9;

#[derive(Debug, PartialEq, Eq)]
enum TemplateTarget {
    Qualified { module: String, method: String },
    Bare(String),
}

pub fn check_body(ctx: &BodyContext, acc: &mut Vec<Diagnostic<LocalRange>>) {
    let code = DiagnosticCode::IncorrectUseOfBspStrTemplate;

    if ctx.is_disabled_with_metadata(code) {
        return;
    }

    let targets = parse_targets(ctx, code);
    if targets.is_empty() {
        return;
    }

    let body = ctx.body();
    let events = BodyEvents::collect(body);
    let mut infer: Option<InferOwnerResult> = None;
    let mut shadowed_receivers: Option<FxHashSet<String>> = None;
    let mut candidates = Vec::new();

    for stmt_events in events.stmts() {
        for root in stmt_events.roots.iter() {
            for call_site in root.calls.iter() {
                if body.is_recovered(call_site.call) {
                    continue;
                }
                let args: &[ExprIdx] = match body.expr(call_site.call) {
                    Expr::MethodCall { receiver, method, args } => {
                        if !matches_qualified_target(
                            ctx,
                            ExprId::from_idx(*receiver),
                            method.as_str(),
                            &targets,
                            &mut infer,
                            &mut shadowed_receivers,
                        ) {
                            continue;
                        }
                        args
                    }
                    Expr::Call { callee, args } => {
                        let callee_id = ExprId::from_idx(*callee);
                        let is_match = match body.expr(callee_id) {
                            Expr::Field { base, field } => matches_qualified_target(
                                ctx,
                                ExprId::from_idx(*base),
                                field.as_str(),
                                &targets,
                                &mut infer,
                                &mut shadowed_receivers,
                            ),
                            Expr::Path(fn_name) => matches_bare_target(fn_name.as_str(), &targets),
                            _ => false,
                        };
                        if !is_match {
                            continue;
                        }
                        args
                    }
                    _ => continue,
                };

                let Some(&template_arg) = args.first() else {
                    continue;
                };
                candidates.push((call_site.call, ExprId::from_idx(template_arg), &args[1..]));
            }
        }
    }

    if candidates.is_empty() {
        return;
    }

    let template_exprs: Vec<ExprId> = candidates.iter().map(|(_, expr, _)| *expr).collect();
    let resolved_map = ctx.static_string_values(&template_exprs);
    let source_map = ctx.source_map();

    for (call_expr_id, template_expr_id, value_args) in candidates {
        let Some(resolved) = resolved_map.get(&template_expr_id) else {
            continue;
        };

        let Some(reason) = validate_resolved_template(resolved, body, value_args) else {
            continue;
        };

        let Some(range) = source_map.expr_range(call_expr_id) else {
            continue;
        };

        acc.push(Diagnostic {
            code,
            message: format!("Некорректное использование шаблонной функции БСП: {reason}"),
            severity: ctx.severity(code),
            range,
            tags: ctx.tags(code),
            fixes: vec![],
        });
    }
}

fn is_builtin_str_template_name(name: &str) -> bool {
    eq_ignore_case(name, "СтрШаблон") || eq_ignore_case(name, "StrTemplate")
}

fn parse_targets(ctx: &BodyContext, code: DiagnosticCode) -> Vec<TemplateTarget> {
    let raw = ctx
        .config
        .get_string_array(code, "templateFunctions")
        .unwrap_or_else(|| DEFAULT_TEMPLATE_FUNCTIONS.iter().map(|s| (*s).to_string()).collect());

    raw.into_iter()
        .filter_map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Some((module, method)) = trimmed.split_once('.') {
                let module = module.trim().fold_lower();
                let method = method.trim().fold_lower();
                if module.is_empty() || method.is_empty() || method.contains('.') {
                    return None;
                }
                Some(TemplateTarget::Qualified { module, method })
            } else {
                // Built-in `СтрШаблон`/`StrTemplate` belongs to `IncorrectUseOfStrTemplate`.
                if is_builtin_str_template_name(trimmed) {
                    return None;
                }
                Some(TemplateTarget::Bare(trimmed.fold_lower()))
            }
        })
        .collect()
}

fn matches_qualified_target(
    ctx: &BodyContext,
    receiver: ExprId,
    method: &str,
    targets: &[TemplateTarget],
    infer: &mut Option<InferOwnerResult>,
    shadowed_receivers: &mut Option<FxHashSet<String>>,
) -> bool {
    let body = ctx.body();
    let Expr::Path(module_name) = body.expr(receiver) else {
        return false;
    };
    let module_lower = module_name.as_str().fold_lower();
    let method_lower = method.fold_lower();
    let name_matches = targets.iter().any(|target| {
        matches!(
            target,
            TemplateTarget::Qualified { module, method }
                if module == &module_lower && method == &method_lower
        )
    });
    if !name_matches {
        return false;
    }

    // A parameter, local variable, module variable, form/object attribute, or exported
    // application-module variable means `receiver.method` calls a value's method, not a common module.
    if ctx.interface_variable_named(module_name).is_some() {
        return false;
    }
    let locals = shadowed_receivers.get_or_insert_with(|| collect_local_names(body));
    if locals.contains(&module_lower) {
        return false;
    }
    let infer = infer.get_or_insert_with(|| ctx.infer());
    !infer.is_nonlocal_value_read(receiver)
}

fn collect_local_names(body: &Body) -> FxHashSet<String> {
    let mut names = FxHashSet::default();
    for (_, binding) in body.bindings_iter() {
        names.insert(binding.name.as_str().fold_lower());
    }
    for (_, stmt) in body.stmts_iter() {
        if let Stmt::Assign { target, .. } = stmt {
            if let Expr::Path(name) = body.expr(ExprId::from_idx(*target)) {
                names.insert(name.as_str().fold_lower());
            }
        }
    }
    names
}

fn matches_bare_target(fn_name: &str, targets: &[TemplateTarget]) -> bool {
    if is_builtin_str_template_name(fn_name) {
        return false;
    }
    let fn_lower = fn_name.fold_lower();
    targets.iter().any(|target| matches!(target, TemplateTarget::Bare(name) if name == &fn_lower))
}

fn validate_resolved_template(
    resolved: &StaticStringValue,
    body: &Body,
    value_args: &[ExprIdx],
) -> Option<String> {
    match resolved {
        StaticStringValue::Literal(template) => validate_bsp_template(template, body, value_args),
        StaticStringValue::Multilingual(branches)
        | StaticStringValue::PartialMultilingual(branches) => {
            for (lang, template) in branches {
                if let Some(reason) = validate_bsp_template(template, body, value_args) {
                    return Some(format!("язык '{lang}': {reason}"));
                }
            }
            None
        }
        StaticStringValue::MultilingualDynamicLang(_) => None,
    }
}

fn validate_bsp_template(template: &str, body: &Body, value_args: &[ExprIdx]) -> Option<String> {
    let bytes = template.as_bytes();
    let mut used = [false; MAX_BSP_PARAMS + 1];
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }

        let next = i + 1;
        if next >= bytes.len() {
            break;
        }

        if bytes[next] == b'%' {
            i += 2;
            continue;
        }

        if bytes[next] == b'(' {
            let num_start = next + 1;
            let mut num_end = num_start;
            while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
                num_end += 1;
            }
            if num_end > num_start && num_end < bytes.len() && bytes[num_end] == b')' {
                let token = std::str::from_utf8(&bytes[i..=num_end]).unwrap_or("%(...)");
                return Some(format!(
                    "синтаксис {token} не поддерживается в БСП; используйте подстановки %1–%9"
                ));
            }
            i += 1;
            continue;
        }

        if bytes[next].is_ascii_digit() {
            let mut num_end = next;
            while num_end < bytes.len() && bytes[num_end].is_ascii_digit() {
                num_end += 1;
            }
            let num_str = std::str::from_utf8(&bytes[next..num_end]).unwrap_or("");
            // Only single-digit `%1`..`%9` tokens are valid; reject `%0`, `%01`, `%10+`.
            if num_str.len() == 1 && (b'1'..=b'9').contains(&bytes[next]) {
                let num = (bytes[next] - b'0') as usize;
                used[num] = true;
            } else {
                return Some(format!(
                    "недопустимый номер подстановки %{num_str}; поддерживаются только %1–%9"
                ));
            }
            i = num_end;
            continue;
        }

        i += 1;
    }

    // Trailing omitted positions (`ПодставитьПараметрыВСтроку("%1", 17,)`) pass defaults rather than
    // extra values; `ExtraCommas` covers trailing comma style separately.
    let effective_param_count = value_args
        .iter()
        .rposition(|&arg| !matches!(body.expr(ExprId::from_idx(arg)), Expr::Missing))
        .map_or(0, |idx| idx + 1);

    if effective_param_count > MAX_BSP_PARAMS {
        return Some(format!(
            "передано аргументов: {effective_param_count}, но функция БСП поддерживает не более {MAX_BSP_PARAMS}"
        ));
    }

    let max_used = (1..=MAX_BSP_PARAMS).rev().find(|&idx| used[idx]).unwrap_or(0);

    if max_used > effective_param_count {
        return Some(format!(
            "шаблон требует не менее {max_used} аргументов, передано {effective_param_count}"
        ));
    }

    if let Some(missing) = (1..max_used).find(|&idx| !used[idx]) {
        return Some(format!("пропущен номер подстановки %{missing}"));
    }

    if let Some(omitted) = (1..=max_used).find(|&idx| {
        used[idx] && matches!(body.expr(ExprId::from_idx(value_args[idx - 1])), Expr::Missing)
    }) {
        return Some(format!("пропущен аргумент для подстановки %{omitted}"));
    }

    if effective_param_count > max_used {
        return Some(format!(
            "переданы лишние аргументы: шаблон использует {max_used}, передано {effective_param_count}"
        ));
    }

    None
}

#[cfg(test)]
mod tests {
    use super::check_body;
    use crate::test_utils::{check_body_diagnostic_with_config, format_diags};
    use crate::{DiagnosticCode, DiagnosticsConfig};
    use expect_test::expect;

    fn enabled_config() -> DiagnosticsConfig {
        let mut config = DiagnosticsConfig::default();
        config.enabled.push(DiagnosticCode::IncorrectUseOfBspStrTemplate);
        config
    }

    #[test]
    fn disabled_by_default() {
        let code = r#"
Процедура Тест()
    Текст = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %2", 17);
КонецПроцедуры
"#;
        let diags =
            check_body_diagnostic_with_config(code, DiagnosticsConfig::default(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn valid_templates_escaped_percent_and_trailing_omitted_arg() {
        let code = r#"
Процедура Тест()
    А = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %1", 17);
    Б = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Скидка %1%% и %2%%", 10, 20);
    В = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Литерал %%1 и %%2");
    Г = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Повтор %1 и %1", 17);
    Д = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Тройной %%%1", 17);
    Е = StringFunctionsClientServer.SubstituteParametersInString("%1 %2 %3 %4 %5 %6 %7 %8 %9", 1, 2, 3, 4, 5, 6, 7, 8, 9);
    Ж = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Техническая строка без параметров");
    З = StringFunctionsClientServer.SubstituteParametersInString("%1", 17,);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn missing_and_omitted_arguments() {
        let code = r#"
Процедура Тест()
    Текст = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %2", 17);
    БезАргов = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %1");
    Пропущен = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("%1 от %2", , 17);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 3:13..3:84
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 2 аргументов, передано 1
              severity: Major
            IncorrectUseOfBspStrTemplate @ 4:16..4:83
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 1 аргументов, передано 0
              severity: Major
            IncorrectUseOfBspStrTemplate @ 5:16..5:89
              message: Некорректное использование шаблонной функции БСП: пропущен аргумент для подстановки %1
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn extra_arguments() {
        let code = r#"
Процедура Тест()
    А = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %1", 17, 18);
    Б = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Без подстановок", 17);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 3:9..3:84
              message: Некорректное использование шаблонной функции БСП: переданы лишние аргументы: шаблон использует 1, передано 2
              severity: Major
            IncorrectUseOfBspStrTemplate @ 4:9..4:87
              message: Некорректное использование шаблонной функции БСП: переданы лишние аргументы: шаблон использует 0, передано 1
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn skipped_placeholder_number() {
        let code = r#"
Процедура Тест()
    Текст = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %1 от %3", 1, 2, 3);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 3:13..3:95
              message: Некорректное использование шаблонной функции БСП: пропущен номер подстановки %2
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn rejects_max_number_zero_leading_zeros_and_parenthesized_syntax() {
        let code = r#"
Процедура Тест()
    Десять = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("%1 %2 %3 %4 %5 %6 %7 %8 %9 %10", 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    Ноль = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %0", 1);
    ВедущийНоль = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %01", 1);
    Скобки = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ %(1)", 1);
    СверхЛимита = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("%1", 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 3:14..3:134
              message: Некорректное использование шаблонной функции БСП: недопустимый номер подстановки %10; поддерживаются только %1–%9
              severity: Major
            IncorrectUseOfBspStrTemplate @ 4:12..4:82
              message: Некорректное использование шаблонной функции БСП: недопустимый номер подстановки %0; поддерживаются только %1–%9
              severity: Major
            IncorrectUseOfBspStrTemplate @ 5:19..5:90
              message: Некорректное использование шаблонной функции БСП: недопустимый номер подстановки %01; поддерживаются только %1–%9
              severity: Major
            IncorrectUseOfBspStrTemplate @ 6:14..6:86
              message: Некорректное использование шаблонной функции БСП: синтаксис %(1) не поддерживается в БСП; используйте подстановки %1–%9
              severity: Major
            IncorrectUseOfBspStrTemplate @ 7:19..7:111
              message: Некорректное использование шаблонной функции БСП: передано аргументов: 10, но функция БСП поддерживает не более 9
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn checks_nstr_multilingual_branches_case_insensitively() {
        let code = r#"
Процедура Тест(Префикс)
    Ок = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСтр("ru = 'Заказ %1'; en = 'Order %1'"),
        17);
    ОшибкаВEn = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСтр("ru = 'Заказ %1'; en = 'Order %2'"),
        17);
    ВерхнийРегистр = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСТР("ru = 'Заказ %2'"),
        17);
    ТолькоRu = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСтр("ru = 'Заказ %1'; en = 'Order %2'", "ru"),
        17);
    КодЯзыка = "ru";
    ТолькоRuИзПеременной = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСтр("ru = 'Заказ %1'; en = 'Order %2'", КодЯзыка),
        17);
    Префикс = "r";
    НедоказанныйЯзык = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(
        НСтр("ru = 'Заказ %1'; en = 'Order %2'", Префикс + "u"),
        17);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 6:17..8:12
              message: Некорректное использование шаблонной функции БСП: язык 'en': шаблон требует не менее 2 аргументов, передано 1
              severity: Major
            IncorrectUseOfBspStrTemplate @ 9:22..11:12
              message: Некорректное использование шаблонной функции БСП: язык 'ru': шаблон требует не менее 2 аргументов, передано 1
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn resolves_local_variable_in_statements_and_headers_and_ignores_mutated_or_dynamic() {
        let code = r#"
Процедура Тест(ПараметрШаблон, Флаг)
    ШаблонОшибка = "Заказ %2";
    А = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ШаблонОшибка, 17);

    ШаблонУсловие = "Заказ %2";
    Если СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ШаблонУсловие, 17) = "" Тогда
    КонецЕсли;

    ШаблонЦикл = "Заказ %2";
    Пока СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ШаблонЦикл, 17) <> "" Цикл
        Прервать;
    КонецЦикла;

    ШаблонОк = НСтр("ru = 'Заказ %1'; en = 'Order %1'");
    Б = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ШаблонОк, 17);

    Мутируемый = "";
    Заполнить(Мутируемый);
    ПослеВызова = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(Мутируемый, 17);

    МутируемыйВУсловии = "%2";
    Если Заполнить(МутируемыйВУсловии) И СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(МутируемыйВУсловии, 17) <> "" Тогда
    КонецЕсли;

    МутируемыйСоседнимАргументом = "Заказ %2";
    ПослеСоседнего = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(МутируемыйСоседнимАргументом, Заполнить(МутируемыйСоседнимАргументом));

    Элементы = Новый Массив(1);
    Элементы[0] = "%2";
    Если СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Items: " + Элементы) <> "" Тогда
    КонецЕсли;

    ПослеВыполнить = "";
    Выполнить("ПослеВыполнить = ""%1""");
    ПослеЭвал = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ПослеВыполнить, 17);

    Если Флаг Тогда
        Условный = "Заказ %1";
    Иначе
        Условный = "Заказ %2";
    КонецЕсли;
    В = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(Условный, 17);

    Г = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(ПараметрШаблон, 17);
    Д = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку("Заказ " + ПараметрШаблон, 17);
КонецПроцедуры
"#;
        let diags = check_body_diagnostic_with_config(code, enabled_config(), check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 4:9..4:82
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 2 аргументов, передано 1
              severity: Major
            IncorrectUseOfBspStrTemplate @ 7:10..7:84
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 2 аргументов, передано 1
              severity: Major
            IncorrectUseOfBspStrTemplate @ 11:10..11:81
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 2 аргументов, передано 1
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn ignores_unrelated_homonyms_shadowed_receivers_and_builtin_str_template() {
        let code = r#"
Процедура Тест()
    А = ДругойМодуль.ПодставитьПараметрыВСтроку("Заказ %2", 17);
    Б = ПодставитьПараметрыВСтроку("Заказ %2", 17);
    В = СтрШаблон("Заказ %2", 17);
    Г = стршаблон("Заказ %(1)", 17);
    Д = StrTemplate("Order %2", 17);
    Данные = Новый ТаблицаЗначений;
    СтрокаТаблицы = Данные.Найти("%2", "Код");
КонецПроцедуры
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::IncorrectUseOfBspStrTemplate,
            serde_json::json!({
                "templateFunctions": [
                    "СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку",
                    "Данные.Найти",
                    "стршаблон"
                ]
            }),
        );
        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#""#]].assert_eq(&format_diags(code, &diags));

        let fixture = test_fixture::CfeFixtureBuilder::new("").build();
        let app_mod = fixture.root().join("Ext/ManagedApplicationModule.bsl");
        std::fs::create_dir_all(app_mod.parent().unwrap()).unwrap();
        std::fs::write(&app_mod, "Перем Данные Экспорт;\nДанные = Новый ТаблицаЗначений;").unwrap();
        let mut global_config = enabled_config();
        global_config.parameters.insert(
            DiagnosticCode::IncorrectUseOfBspStrTemplate,
            serde_json::json!({ "templateFunctions": ["Данные.Найти"] }),
        );
        let diags = crate::test_utils::check_with_cfe_config(
            "Процедура Тест()\n    Х = Данные.Найти(\"%2\", \"Код\");\nКонецПроцедуры",
            fixture,
            global_config,
        );
        assert!(!diags.iter().any(|d| d.code == DiagnosticCode::IncorrectUseOfBspStrTemplate));
    }

    #[test]
    fn supports_custom_template_functions_and_nested_calls() {
        let code = r#"
Процедура Тест()
    Сообщить(МойМодуль.ФорматСтроки("Заказ %2", 17));
    Возврат ЛокальнаяОбертка("Заказ %1", 17, 18);
КонецПроцедуры
"#;
        let mut config = enabled_config();
        config.parameters.insert(
            DiagnosticCode::IncorrectUseOfBspStrTemplate,
            serde_json::json!({
                "templateFunctions": ["МойМодуль.ФорматСтроки", "ЛокальнаяОбертка", "стршаблон"]
            }),
        );

        let diags = check_body_diagnostic_with_config(code, config, check_body);
        expect![[r#"
            IncorrectUseOfBspStrTemplate @ 3:14..3:52
              message: Некорректное использование шаблонной функции БСП: шаблон требует не менее 2 аргументов, передано 1
              severity: Major
            IncorrectUseOfBspStrTemplate @ 4:13..4:49
              message: Некорректное использование шаблонной функции БСП: переданы лишние аргументы: шаблон использует 1, передано 2
              severity: Major"#]]
        .assert_eq(&format_diags(code, &diags));
    }

    #[test]
    fn diamond_deep_chain_and_concat_dag_stay_bounded() {
        let mut diamond = String::from("Procedure Test(P)\n");
        for i in 1..=10 {
            let rhs = if i == 1 { "\"%1\"".to_owned() } else { format!("T{}", i - 1) };
            for j in 0..8 {
                let head = match j {
                    0 => "If P = 0 Then".to_owned(),
                    7 => "Else".to_owned(),
                    _ => format!("ElsIf P = {j} Then"),
                };
                diamond.push_str(&format!("{head}\n    T{i} = {rhs};\n"));
            }
            diamond.push_str("EndIf;\n");
        }
        diamond.push_str(
            "X = StringFunctionsClientServer.SubstituteParametersInString(T10, 17);\nEndProcedure\n",
        );
        assert!(
            check_body_diagnostic_with_config(&diamond, enabled_config(), check_body).is_empty()
        );

        let mut chain = String::from("Procedure Test()\n    T0 = \"%1\";\n");
        for i in 1..=2048 {
            chain.push_str(&format!("    T{i} = T{};\n", i - 1));
        }
        chain.push_str(
            "    X = StringFunctionsClientServer.SubstituteParametersInString(T2048, 1);\nEndProcedure\n",
        );
        assert!(check_body_diagnostic_with_config(&chain, enabled_config(), check_body).is_empty());

        let concat_dag = format!(
            "Procedure Test()\n    S = \"1\";\n{}    X = StringFunctionsClientServer.SubstituteParametersInString(\"%\" + S);\nEndProcedure\n",
            "    S = S + S + S + S + S + S + S + S;\n".repeat(7),
        );
        assert!(
            check_body_diagnostic_with_config(&concat_dag, enabled_config(), check_body).is_empty()
        );

        let aliased_params = r#"
Procedure CheckTemplate(T, Other)
    T = "%2";
    Other = "%1";
    X = StringFunctionsClientServer.SubstituteParametersInString(T, 17);
EndProcedure
"#;
        assert!(check_body_diagnostic_with_config(aliased_params, enabled_config(), check_body)
            .is_empty());

        let mut nstr_dag = String::from(
            "Procedure Test(P)\n    T0 = NStr(\"ru='%1'; en='%2'\", \"r\" + \"u\");\n",
        );
        for i in 1..=30 {
            let j = i - 1;
            nstr_dag.push_str(&format!(
                "    If P Then\n        T{i} = T{j};\n    Else\n        T{i} = T{j};\n    EndIf;\n"
            ));
        }
        nstr_dag.push_str(
            "    X = StringFunctionsClientServer.SubstituteParametersInString(T30, 17);\nEndProcedure\n",
        );
        assert!(
            check_body_diagnostic_with_config(&nstr_dag, enabled_config(), check_body).is_empty()
        );

        let mut mixed_receiver = test_fixture::CfeFixtureBuilder::new("");
        mixed_receiver.add_base_module(
            "Писатель",
            "Процедура ОбработатьАргумент(А) Экспорт\n    А = \"%1\";\nКонецПроцедуры",
        );
        mixed_receiver.add_base_module(
            "Читатель",
            "Процедура ОбработатьАргумент(Знач А) Экспорт\nКонецПроцедуры",
        );
        let src = r#"
Процедура Проба(Флаг)
    Шаблон = "%2";
    Если Флаг Тогда
        Исполнитель = Писатель;
    Иначе
        Исполнитель = Читатель;
    КонецЕсли;
    Исполнитель.ОбработатьАргумент(Шаблон);
    Х = СтроковыеФункцииКлиентСервер.ПодставитьПараметрыВСтроку(Шаблон, 17);
КонецПроцедуры
"#;
        let diags =
            crate::test_utils::check_with_cfe_config(src, mixed_receiver.build(), enabled_config());
        assert!(!diags.iter().any(|d| d.code == DiagnosticCode::IncorrectUseOfBspStrTemplate));
    }
}
